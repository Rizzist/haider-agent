"""R9 and R11 read the same live TUI sampler, including historical ticks."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from time_units import time_record
from run_seal import Collection, SEAL, save_output, SCHEMA
from materialize import materialize

REPORT = Path(__file__).with_name("report_table.py")
RATIO = dict(mach_timebase_numer=125, mach_timebase_denom=3)
ONE = dict(mach_timebase_numer=1, mach_timebase_denom=1)


def observation(value=4_800_000, *, ratio=RATIO, unit="mach_ticks", legacy=False, key="cpu_mach_ticks"):
    start = {"pid": 42, "start_ticks": 1, key: 0, "monotonic_ns": 10_000_000}
    end = {"pid": 42, "start_ticks": 1, "monotonic_ns": 2_010_000_000, key: value}
    if not legacy:
        start["time_fields"] = {"monotonic_ns": time_record("nanoseconds", "monotonic clock")}
        start["time_fields"][key] = time_record(unit, "CPU fixture", **ratio)
        end["time_fields"] = dict(start["time_fields"])
    for sample in (start, end):
        sample.update(program_before="/bin/haider-tui", program_after="/bin/haider-tui")
    return {"tui": {"pid": 42, "program": "/bin/haider-tui", "painted_monotonic_ns": 10_000_000,
                    "samples": [start, end]}}


def complete(row, scenario, repeat):
    row.update(repeat=repeat, session_id="session")
    turns = [dict(index=i, run_id=str(i), session_id="session", exit_code=0) for i in range(3)]
    if scenario == "r9":
        row["turns"] = turns
    else:
        row["turn"] = turns[0]


class LiveTuiReportTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.raw = Path(directory.name)
        (self.raw / "cells.json").write_text('{"cells":[]}')
        self.sidecar = self.raw / "helper-timebase-correction.json"

    def write(self, name, rows):
        path = self.raw / (name + "-n5") / "report.json"
        path.parent.mkdir(exist_ok=True)
        sha = "a"*64
        for i, row in enumerate(rows, 1):
            complete(row, name.split("-")[0], i)
        path.write_text(json.dumps(dict(schema=SCHEMA[name.split("-")[0]], repeats=len(rows), rows=rows,
                                        hashes_unchanged=True, sha256_before=sha, sha256_after=sha,
                                        daemon_sha256_before=sha, daemon_sha256_after=sha)))
        return path

    def render(self):
        (self.raw / SEAL).unlink(missing_ok=True)
        c = Collection(self.raw)
        for file in self.raw.glob("r*-n5/report.json"):
            row, arm, *rest = file.parent.name.split("-")
            c.record(file, row, arm, dict.fromkeys(("haiderd","haider-tui"),"a"*64), None, paired="paired" in rest)
        c.finish()
        save_output(self.raw / "cells.json", materialize(self.raw))
        for flags in ([],):
            result = subprocess.run(
                [sys.executable, "-B", str(REPORT), str(self.raw / "cells.json"), *flags],
                check=True, text=True, capture_output=True, timeout=10,
            )
            rows = [list(map(str.strip, line.split("|"))) for line in result.stdout.splitlines()
                    if line.startswith(("| R9 |", "| R11 |"))]
            self.assertEqual(len(rows), 6)
            yield {f"{row[1].lower()}-{row[2]}": (row[6], row[7]) for row in rows}

    def test_tagged_samples_ignore_any_sidecar(self):
        for row in ("r9", "r11"):
            for version in ("971", "972", "973"):
                name = f"{row}-{version}"
                self.write(name, [observation()])

        for data in (None, json.dumps(ONE), "[1]", "{"):
            if data is not None:
                self.sidecar.write_text(data)
            for cells in self.render():
                for cpu, wall in cells.values():
                    self.assertIn("200.00 ± 0.00 ms TUI-only", cpu)
                    self.assertIn("2000.00 ± 0.00 ms TUI paint", wall)

    def test_convert_each_observation_before_median_and_spread(self):
        self.sidecar.write_text(json.dumps(RATIO))
        self.write("r9-973", [
            observation(), observation(204_000_000, ratio=ONE),
            observation(198_000_000, unit="nanoseconds"), observation(202_000, unit="microseconds"),
        ])
        for cells in self.render():
            self.assertIn("201.00 ± 2.00 ms TUI-only", cells["r9-973"][0])

    def test_invalid_records_never_inherit_sidecar_or_disappear_from_cohort(self):
        self.sidecar.write_text(json.dumps(RATIO))
        for version, bad in zip(("971", "972", "973"), ([], None, {})):
            sample = observation()
            sample["tui"]["samples"][-1]["time_fields"] = bad
            self.write("r9-" + version, [observation(), sample])
        self.write("r11-971", [observation(), observation(unit="unknown")])
        self.write("r11-972", [observation(), observation(ratio={"mach_timebase_numer": 125})])
        self.write("r11-973", [observation(), observation(ratio={**RATIO, "mach_timebase_denom": 0})])
        for cells in self.render():
            for cpu, _ in cells.values():
                self.assertEqual(cpu, "unavailable — unit unknown (n=2)")
            self.assertIn("unavailable", cells["r11-973"][1])

    def test_clock_endpoints_and_cpu_use_independent_records(self):
        tagged = observation()
        start, end = tagged["tui"]["samples"]
        start.update(time_fields={
            "monotonic_ns": time_record("microseconds", "converted clock")})
        self.write("r9-971", [tagged])
        end["time_fields"].pop("monotonic_ns")
        self.write("r11-971", [tagged])
        for cells in self.render():
            self.assertIn("unavailable", cells["r9-971"][1])
            self.assertEqual(cells["r11-971"][1], "unavailable — unit unknown (n=1)")
            self.assertIn("200.00 ± 0.00 ms", cells["r11-971"][0])

    def test_untagged_ticks_do_not_inherit_sidecar(self):
        self.write("r9-971", [observation(legacy=True)])
        self.write("r11-972", [observation(legacy=True, key="cpu_ns")])
        self.write("r9-973", [observation(200_000_000, ratio=ONE)])
        for ratio in (None, [], {}, {"mach_timebase_numer": 125}, {**RATIO, "mach_timebase_denom": 0},
                      {**RATIO, "mach_timebase_denom": True}, {**RATIO, "mach_timebase_numer": "125"},
                      {**RATIO, "mach_timebase_numer": 2**32}, RATIO):
            if ratio is not None:
                self.sidecar.write_text(json.dumps(ratio))
            with self.subTest(ratio=ratio):
                for cells in self.render():
                    for row in ("r9-971", "r11-972"):
                        expected = "unit unknown"
                        self.assertIn(expected, cells[row][0])
                        self.assertIn("unavailable", cells[row][1])
                    self.assertIn("200.00 ± 0.00 ms", cells["r9-973"][0])

    def test_invalid_json_and_containers_are_local_to_the_row(self):
        self.sidecar.write_text("{")
        self.write("r9-971", []).write_text("{")
        self.write("r9-972", [{"tui": {"samples": [None]}}])
        self.write("r9-973", [observation(legacy=True)])
        self.write("r11-971", [observation()])
        (self.raw / "warm-971-n5").mkdir()
        (self.raw / "warm-971-n5/report.json").write_text("{")
        for version, kind in (("972", "paired"), ("973", "paired-v2")):
            self.write(f"r11-{version}-{kind}", [{"workload_timing": {"product_cpu_ms": 15.5, "wall_ms": 27}}])
        for cells in self.render():
            for version in ("971", "972", "973"):
                self.assertIn("unavailable", cells["r9-" + version][0])
            self.assertIn("200.00 ± 0.00 ms", cells["r11-971"][0])
            for version in ("972", "973"):
                cpu, wall = cells["r11-" + version]
                self.assertIn("unavailable", cpu)
                self.assertIn("27.00 ± 0.00 ms first turn", wall)
