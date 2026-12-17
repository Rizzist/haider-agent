"""A broken observation must not change unrelated census measurements."""

from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import conformance_rounds as collector
import report_table
from measurements import EXPECTED
from run_seal import Collection, SCHEMA, SEAL, save_output
from materialize import materialize
from time_units import time_record


def clock(n):
    return {"pid": 42, "start_ticks": 1, "monotonic_ns": n, "time_fields": {
        "monotonic_ns": time_record("nanoseconds", "test clock")}}


def snapshot(seconds):
    counters = {"user_cpu_ns": int((1 + seconds) * 1_000_000), "system_cpu_ns": 2_000_000,
                "capture_wall_ns": int((1 + seconds) * 1_000_000_000)}
    return {"capture_start_s": seconds, "actual_offset_s": seconds, "timer_side_valid": True,
            "rusage_v6": {"pid": 42, "start_ticks": 1, **counters, "time_fields": {
        k: time_record("nanoseconds", "test helper") for k in counters}}}


def inputs():
    from test_measurements import burst, r8_run
    return {
        "r1-971-n5/report.json": {"runs": [
            {"pid": 42, "samples": [clock(1), clock(5_000_001)], "snapshots": {"10s": snapshot(10)}}]},
        "r2-971.json": {"samples": [{"process_tree_cpu_ms": 14.5, "wall_ms": 9.5, "terminal_kind": "done"}]},
        "conformance-971-good/report.json": {"rounds": [
            {"large_reply": {"name": collector.LARGE, "status": "PASS",
                             "evidence": {"cpu_total_ms": 17.5, "harness_wall_ms": 10.5}}}]},
        "warm-971-n5/report.json": {"rows": [burst()]},
        "r8-971-n5/report.json": {"runs": [dict(r8_run(w), toggle={}) for w in (1, 2, 4, 8)]},
        "r11-973-paired-v2-n5/report.json": {"rows": [
            {"session_id": "s", "turn": {"index": 0, "session_id": "s", "run_id": "r", "exit_code": 0, "client_tree_cpu_ms": 3}, "workload_timing": {
                "cli_turn_tree_cpu_ms": 3, "tui_tree_cpu_ms": 2, "daemon_lifetime_tree_cpu_ms": 10.5,
                "product_cpu_ms": 15.5, "wall_ms": 28}}]},
    }


class IsolationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.cells = self.root / "cells.json"
        self.cells.write_text('{"cells": []}')

    def render(self, documents):
        (self.root / SEAL).unlink(missing_ok=True)
        c = Collection(self.root)
        hashes = EXPECTED["971"]
        for name, data in documents.items():
            path = self.root / name
            path.parent.mkdir(exist_ok=True)
            scenario = name.split("-")[0]
            key, rows = next(iter(data.items()))
            n = len(rows) // (4 if scenario == "r8" else 1)
            for i, row in enumerate(rows):
                row.update(repeat=1 + (i // 4 if scenario == "r8" else i), index=i+1, round=i)
            arm = "973" if scenario == "r11" else "971"
            doc = dict(data, schema=SCHEMA[scenario], contender=arm, repeats=n, expected_rounds=n,
                       parameters=dict(measured=n), mode="one-shot", failures=[], sessions_per_burst=60,
                       toggles={}, hashes_unchanged=True, binaries={k:dict(sha256=v) for k,v in hashes.items()})
            for when in ("before","after"):
                doc["sha256_"+when] = hashes["haider-tui" if scenario=="r11" else "haiderd"]
                doc["daemon_sha256_"+when] = hashes["haiderd"]
                doc["original_sha256_"+when] = hashes["haider"]
                doc["binary_hashes_"+when] = hashes
            path.write_text(json.dumps(doc))
            c.record(path, scenario, arm, hashes, n, paired=scenario=="r11")
        c.finish()
        save_output(self.cells, materialize(self.root))
        for flags in ([],):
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
            ("R3", "large_reply", {"status": "MISSING"}, "both", "missing or failed case"),
            ("R3", "large_reply.evidence", absent, "both", "missing evidence"),
            ("R3", "large_reply.evidence", [], "both", "invalid evidence"),
            ("R3", "large_reply.evidence.cpu_total_ms", absent, "cpu", "missing cpu_total_ms"),
            ("R3", "large_reply.evidence.harness_wall_ms", absent, "wall", "missing harness_wall_ms"),
            ("R4", "burst_duration_s", None, "wall", "invalid burst_duration_s"),
            ("R4", "turns", [{}], "cpu", "incomplete burst"),
            ("R4", "turns", [], "cpu", "missing turns"),
            ("R4", "turns", [None], "cpu", "incomplete burst"),
            ("R4", "snapshots.0", absent, "cpu", "missing 0"),
            ("R5", "snapshots.5", None, "both", "invalid 5"),
            ("R5", "snapshots.5", absent, "both", "missing 5"),
            ("R6", "snapshots.15", absent, "both", "missing 15"),
            ("R6", "snapshots.15.rusage_v6", [], "both", "invalid rusage_v6"),
            ("R7", "snapshots.60", absent, "both", "missing 60"),
            ("R7", "snapshots.60.rusage_v6.capture_wall_ns", absent, "both", "missing capture_wall_ns"),
            ("R7", "snapshots.60.rusage_v6.user_cpu_ns", absent, "both", "missing user_cpu_ns"),
            ("R8", "turn_wall_ns", None, "wall", "invalid turn_wall_ns"),
            ("R8", "turn_wall_ns", absent, "wall", "missing turn_wall_ns"),
            ("R8", "turn_cpu_ms", absent, "cpu", "missing turn_cpu_ms"),
            ("R8", "width", absent, "both", "missing repetition"),
            ("R8", "width", True, "both", "missing repetition"),
        ]
        for bad in (True, "1", -1, [], {}, 10 ** 400):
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
                    if key == "turns":
                        for j in range(4, 8):
                            for value in actual[f"R{j}", "971"][1:]:
                                self.assertIn("failed repetition", value)
                        self.assertEqual({k:v for k,v in actual.items() if k[0] not in ("R4","R5","R6","R7")},
                                         {k:v for k,v in expected.items() if k[0] not in ("R4","R5","R6","R7")})
                        continue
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
                    # Whole snapshots and streams also feed the memory columns.
                    for i in range(3):
                        affected_cell = actual[row, "971"][i]
                        if affected_cell != expected[row, "971"][i]:
                            self.assertIn("unavailable", affected_cell)
                            actual[row, "971"][i] = expected[row, "971"][i]
                    self.assertEqual(actual, expected)

    def test_unusable_primary_input_is_fatal(self):
        for value in ("{", "[]", '{"cells": {}}', '{"cells": [null]}'):
            self.cells.write_text(value)
            with mock.patch.object(sys, "argv", ["report_table", str(self.cells)]), self.assertRaises(SystemExit):
                report_table.main()

    def test_invalid_byte_count_is_local(self):
        data = inputs()
        usage = data["warm-971-n5/report.json"]["rows"][0]["snapshots"]["0"]["rusage_v6"]
        usage["rss_bytes"] = None
        for rows in self.render(data):
            self.assertIn("unavailable", rows["R4", "971"][1])
            self.assertIn("0.01 ±", rows["R4", "971"][2])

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
        c = Collection(self.root)
        c.record(output / "report.json", "conformance", "971", dict(haider=report["original_sha256_after"]), 2)
        c.finish()
        for value in materialize(self.root)["timing"]["971"]["R3"]:
            self.assertIn("unavailable", value)

    def test_collector_handles_unreadable_or_absent_cases(self):
        path = self.root / "round.json"
        for data in ("{", "null", '{"cases": [null]}', '{"cases": {}}'):
            path.write_text(data)
            self.assertEqual(collector.round_result(path)["large_reply"]["status"], "MISSING")
