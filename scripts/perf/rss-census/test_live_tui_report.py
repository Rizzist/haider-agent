"""R9 and R11 read the same live TUI sampler, including historical ticks."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from time_units import time_record

REPORT = Path(__file__).with_name("report_table.py")
RATIO = dict(mach_timebase_numer=125, mach_timebase_denom=3)
ONE = dict(mach_timebase_numer=1, mach_timebase_denom=1)


def observation(value=4_800_000, *, ratio=RATIO, unit="mach_ticks", legacy=False, key="cpu_mach_ticks"):
    start = {"monotonic_ns": 10_000_000}
    end = {"monotonic_ns": 38_000_000, key: value}
    if not legacy:
        start["time_fields"] = {"monotonic_ns": time_record("nanoseconds", "monotonic clock")}
        end["time_fields"] = {**start["time_fields"], key: time_record(unit, "CPU fixture", **ratio)}
    return {"tui": {"samples": [start, end]}}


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
        path.write_text(json.dumps({"rows": rows}))
        return path

    def render(self):
        for flags in ([], ["--legacy-helper-ticks"]):
            result = subprocess.run(
                [sys.executable, "-B", str(REPORT), str(self.raw / "cells.json"), *flags],
                check=True, text=True, capture_output=True, timeout=10,
            )
            rows = [list(map(str.strip, line.split("|"))) for line in result.stdout.splitlines()
                    if line.startswith(("| R9 |", "| R11 |"))]
            self.assertEqual(len(rows), 6)
            yield {f"{row[1].lower()}-{row[2]}": (row[6], row[7]) for row in rows}

    def test_tagged_samples_ignore_any_sidecar_and_partial_pair(self):
        for row in ("r9", "r11"):
            for version in ("971", "972", "973"):
                name = f"{row}-{version}"
                self.write(name, [observation()])
                self.write(name + "-paired-v2", [{"workload_timing": {"product_cpu_ms": 1, "wall_ms": 2}}, {}])
        for data in (None, json.dumps(ONE), "[1]", "{"):
            if data is not None:
                self.sidecar.write_text(data)
            for cells in self.render():
                for cpu, wall in cells.values():
                    self.assertIn("200.00 ± 0.00 ms TUI-only", cpu)
                    self.assertIn("28.00 ± 0.00 ms TUI paint", wall)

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
            self.assertIn("28.00 ± 0.00 ms", cells["r11-973"][1])

    def test_clock_endpoints_and_cpu_use_independent_records(self):
        tagged = observation()
        start, end = tagged["tui"]["samples"]
        start.update(monotonic_ns=10_000, time_fields={
            "monotonic_ns": time_record("microseconds", "converted clock")})
        self.write("r9-971", [tagged])
        end["time_fields"].pop("monotonic_ns")
        self.write("r11-971", [tagged])
        for cells in self.render():
            self.assertIn("28.00 ± 0.00 ms", cells["r9-971"][1])
            self.assertEqual(cells["r11-971"][1], "unavailable — unit unknown (n=1)")
            self.assertIn("200.00 ± 0.00 ms", cells["r11-971"][0])

    def test_legacy_ticks_require_a_valid_saved_ratio(self):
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
                        expected = "200.00 ± 0.00 ms" if ratio == RATIO else "unit unknown"
                        self.assertIn(expected, cells[row][0])
                        self.assertIn("28.00 ± 0.00 ms", cells[row][1])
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
                self.assertIn("15.50 ± 0.00 ms turn CLIs", cpu)
                self.assertIn("27.00 ± 0.00 ms first turn", wall)
