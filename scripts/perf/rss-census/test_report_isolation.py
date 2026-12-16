"""A broken observation must not change unrelated census measurements."""

from contextlib import redirect_stderr, redirect_stdout
import io
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import conformance_rounds as collector
import report_table
from time_units import time_record


def clock(n):
    return {"monotonic_ns": n, "time_fields": {
        "monotonic_ns": time_record("nanoseconds", "test clock")}}


def snapshot(seconds):
    counters = {"user_cpu_ns": (1 + seconds) * 1_000_000, "system_cpu_ns": 2_000_000,
                "capture_wall_ns": (1 + seconds) * 1_000_000_000}
    return {"rusage_v6": {**counters, "time_fields": {
        k: time_record("nanoseconds", "test helper") for k in counters}}}


def inputs():
    return {
        "r1-971-n5/report.json": {"runs": [
            {"samples": [clock(1), clock(5_000_001)], "snapshots": {"10s": snapshot(10)}}]},
        "r2-971.json": {"samples": [{"process_tree_cpu_ms": 14.5, "wall_ms": 9.5}]},
        "conformance-971-good/report.json": {"rounds": [
            {"large_reply": {"evidence": {"cpu_total_ms": 17.5, "harness_wall_ms": 10.5}}}]},
        "warm-971-n5/report.json": {"rows": [
            {"burst_duration_s": 3, "turns": [{"client_cpu_ms": 7}],
             "snapshots": {str(t): snapshot(t) for t in (0, 5, 15, 60)}}]},
        "r8-971-n5/report.json": {"runs": [
            {"width": w, "turn_cpu_ms": 2 * w, "turn_wall_ns": w * 1_000_000}
            for w in (1, 2, 4, 8)]},
        "r11-973-paired-v2-n5/report.json": {"rows": [
            {"workload_timing": {"product_cpu_ms": 15.5, "wall_ms": 28}}]},
    }


class IsolationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.cells = self.root / "cells.json"
        self.cells.write_text('{"cells": []}')

    def render(self, documents):
        for name, data in documents.items():
            path = self.root / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(json.dumps(data))
        for flags in ([], ["--legacy-helper-ticks"]):
            output = io.StringIO()
            with mock.patch.object(sys, "argv", ["report_table", str(self.cells), *flags]), redirect_stdout(output):
                report_table.main()
            rows = {}
            for line in output.getvalue().splitlines()[2:]:
                row, version, *values = map(str.strip, line.split("|")[1:-1])
                rows[row, version] = values
            self.assertEqual(len(rows), 33)
            self.assertIn("15.50 ± 0.00 ms", rows["R11", "973"][3])
            self.assertIn("28.00 ± 0.00 ms", rows["R11", "973"][4])
            yield rows

    def test_nested_observations(self):
        # Two observations per group. Discarding just the damaged one would
        # produce plausible medians and a false n=1.
        def paired():
            documents = inputs()
            for name, data in inputs().items():
                for key, rows in data.items():
                    documents[name][key].extend(rows)
            return documents

        control = list(self.render(paired()))
        absent = object()
        cases = [
            ("R1", "samples", [], "wall", "missing samples"),
            ("R1", "samples", [clock(1)], "wall", "missing clock"),
            ("R1", "samples", [None, clock(1)], "wall", "invalid record"),
            ("R1", "snapshots.10s.rusage_v6", None, "cpu", "invalid rusage_v6"),
            ("R1", "snapshots.10s", absent, "cpu", "missing 10s"),
            ("R1", "snapshots", [], "cpu", "invalid snapshots"),
            ("R2", "process_tree_cpu_ms", absent, "cpu", "missing process_tree_cpu_ms"),
            ("R2", "wall_ms", absent, "wall", "missing wall_ms"),
            ("R3", "large_reply", absent, "both", "missing large_reply"),
            ("R3", "large_reply", {"status": "MISSING"}, "both", "missing large_reply"),
            ("R3", "large_reply.evidence", absent, "both", "missing evidence"),
            ("R3", "large_reply.evidence", [], "both", "invalid evidence"),
            ("R3", "large_reply.evidence.cpu_total_ms", absent, "cpu", "missing cpu_total_ms"),
            ("R3", "large_reply.evidence.harness_wall_ms", absent, "wall", "missing harness_wall_ms"),
            ("R4", "burst_duration_s", None, "wall", "invalid burst_duration_s"),
            ("R4", "turns", [{}], "cpu", "missing client_cpu_ms"),
            ("R4", "turns", [], "cpu", "missing turns"),
            ("R4", "turns", [None], "cpu", "invalid record"),
            ("R4", "snapshots.0", absent, "cpu", "missing 0"),
            ("R5", "snapshots.5", None, "both", "invalid 5"),
            ("R5", "snapshots.5", absent, "both", "missing 5"),
            ("R6", "snapshots.15", absent, "both", "missing 15"),
            ("R6", "snapshots.15.rusage_v6", [], "both", "invalid rusage_v6"),
            ("R7", "snapshots.60", absent, "both", "missing 60"),
            ("R7", "snapshots.60.rusage_v6.capture_wall_ns", absent, "wall", "missing capture_wall_ns"),
            ("R7", "snapshots.60.rusage_v6.user_cpu_ns", absent, "cpu", "missing user_cpu_ns"),
            ("R8", "turn_wall_ns", None, "wall", "invalid turn_wall_ns"),
            ("R8", "turn_wall_ns", absent, "wall", "missing turn_wall_ns"),
            ("R8", "turn_cpu_ms", absent, "cpu", "missing turn_cpu_ms"),
            ("R8", "width", absent, "both", "missing width"),
            ("R8", "width", True, "both", "invalid width"),
        ]
        for bad in (True, "1", -1, [], {}, float("inf"), float("nan"), 10 ** 400):
            cases.append(("R2", "wall_ms", bad, "wall", "invalid wall_ms"))

        for row, key, bad, affected, reason in cases:
            with self.subTest(row=row, key=key, bad=bad):
                documents = paired()
                source = {"R1": "r1-", "R2": "r2-", "R3": "conformance-", "R8": "r8-"}.get(row, "warm-")
                data = next(d for name, d in documents.items() if name.startswith(source))
                item = next(iter(data.values()))[0]
                *parents, leaf = key.split(".")
                for name in parents:
                    item = item[name]
                if bad is absent:
                    del item[leaf]
                else:
                    item[leaf] = bad
                for expected, actual in zip(control, self.render(documents)):
                    damaged = {(row, "971"): affected}
                    if key == "snapshots.0":
                        damaged.update({(r, "971"): "both" for r in ("R5", "R6", "R7")})
                    for label, metrics in damaged.items():
                        for index, metric in ((3, "cpu"), (4, "wall")):
                            if metrics in (metric, "both"):
                                cell = actual[label][index]
                                self.assertIn(reason, cell)
                                if key != "width":
                                    self.assertIn("(n=2)", cell)
                                if row == "R8":
                                    self.assertIn(expected[label][index].split("w2:")[1], cell)
                                actual[label][index] = expected[label][index]
                    self.assertEqual(actual, expected)

    def test_unusable_primary_input_is_fatal(self):
        for value in ("{", "[]", '{"cells": {}}', '{"cells": [null]}'):
            self.cells.write_text(value)
            with self.assertRaises(SystemExit) as exc, redirect_stderr(io.StringIO()):
                list(self.render({}))
            self.assertNotEqual(exc.exception.code, 0)

    def test_invalid_byte_count_is_local(self):
        self.cells.write_text(json.dumps({"cells": [
            {"id": "R1-971-daemon-rss_peak_bytes", "total_bytes": None},
            {"id": "R1-971-daemon-10s-footprint_bytes", "total_bytes": 1 << 20, "spread_bytes": 0, "n": 2}]}))
        for rows in self.render(inputs()):
            self.assertEqual(rows["R1", "971"][0], "unavailable — invalid total_bytes")
            self.assertIn("1.00 ± 0.00 MiB", rows["R1", "971"][2])

    def test_collector_records_missing_result_before_failing(self):
        output = self.root / "conformance-971-good"
        output.mkdir()
        good = {"overall": "PASS", "cases": [
            {"name": name, "status": "PASS", "evidence": {
                "peak_rss_bytes": 20000, "cpu_total_ms": 17.5, "harness_wall_ms": 10.5}}
            for name in collector.NO_TOOL | {collector.LARGE}]}
        (output / "round-1.json").write_text(json.dumps(good))  # stale output

        def run(argv, **kwargs):
            if argv[argv.index("--round-index") + 1] == "0":
                Path(argv[-1]).write_text(json.dumps(good))
                return subprocess.CompletedProcess(argv, 0, "", "")
            return subprocess.CompletedProcess(argv, 1, "", "")

        argv = ["collector", "--executable", "fixture", "--original", str(self.cells),
                "--output", str(output), "--rounds", "2"]
        with mock.patch.object(sys, "argv", argv), mock.patch.object(collector, "ADAPTER", self.cells), \
                mock.patch.object(collector, "slot_state", return_value={}), \
                mock.patch.object(subprocess, "run", run), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "incomplete"):
                collector.main()
        report = json.loads((output / "report.json").read_text())
        self.assertEqual(report["rounds"], json.loads((output / "runs.json").read_text()))
        self.assertIsNone(report["large_reply_peak_bytes"])
        self.assertEqual(report["rounds"][0]["large_reply"]["status"], "PASS")
        self.assertEqual(report["rounds"][1]["large_reply"], {"status": "MISSING", "reason": "missing report"})
        from measurements import EXPECTED
        with mock.patch.dict(EXPECTED["971"], haider=hashlib.sha256(self.cells.read_bytes()).hexdigest()):
            for rows in self.render({"r11-973-paired-v2-n5/report.json": inputs()["r11-973-paired-v2-n5/report.json"]}):
                for value in rows["R3", "971"][3:]:
                    self.assertEqual(value, "unavailable — missing large_reply result (n=2)")

    def test_collector_handles_unreadable_or_absent_cases(self):
        path = self.root / "round.json"
        for data in ("{", "null", '{"cases": [null]}', '{"cases": {}}'):
            path.write_text(data)
            self.assertEqual(collector.round_result(path)["large_reply"]["status"], "MISSING")
