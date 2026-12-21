"""CPU-unit controls through the report CLI, including Astra's native probe.

The same native-counter sample is placed in six labelled report fixtures.
These are dimensional controls, not replay workload measurements.
"""

import importlib.util
import json
import os
from pathlib import Path
import re
import resource
import subprocess
import sys
import tempfile
import time
import unittest

from measurements import elapsed, snapshot_cpu_ms, Group, VERSIONS, SIZES, EXPECTED
from materialize import materialize
from run_seal import Collection, SCHEMA, save_output
from snapshot import parse_regions
from time_units import time_ms, time_record

HERE = Path(__file__).resolve().parent
TIMEBASE = {"mach_timebase_numer": 125, "mach_timebase_denom": 3}


class ReportTimingTests(unittest.TestCase):
    def report(self, sample, *, helper=None, helper_timebase=TIMEBASE):
        with tempfile.TemporaryDirectory() as temporary:
            raw = Path(temporary)
            c = Collection(raw)
            if helper_timebase is not None:
                (raw / "helper-timebase-correction.json").write_text(json.dumps(helper_timebase))
            for version in VERSIONS:
                builds = EXPECTED.get(version, EXPECTED["971"])
                for count in SIZES:
                    path = raw / f"tui-{version}-{count}"
                    path.mkdir()
                    data = dict(sample, run=1, tui_replay_rows=count, tui_sha256=builds["haider-tui"])
                    summary = path / "summary.json"
                    summary.write_text(json.dumps(dict(schema=SCHEMA["tui"], runs=1, samples=[data])))
                    c.record(summary, "tui", version, builds, 1, size=count)
                if helper is not None:
                    path = raw / f"r1-{version}-n5"
                    path.mkdir()
                    report = path / "report.json"
                    report.write_text(json.dumps(dict(schema=SCHEMA["r1"], repeats=1, contender=version,
                        binary_hashes_before=builds, binary_hashes_after=builds, hashes_unchanged=True,
                        runs=[dict(pid=1, repeat=1, snapshots={"10s":dict(helper,
                            capture_start_s=10, actual_offset_s=10, timer_side_valid=True)})])))
                    c.record(report, "r1", version, builds, 1)
            c.finish()
            save_output(raw / "cells.json", materialize(raw))
            done = subprocess.run([sys.executable, "-B", str(HERE / "report_table.py"),
                                   str(raw / "cells.json")], capture_output=True, text=True, check=True)
            return [done.stdout]

    def assert_r10_cpu(self, sample, expected_ms):
        for output in self.report(sample):
            rows = [line for line in output.splitlines() if line.startswith("| R10 |")]
            self.assertEqual(len(rows), 3)
            values = [float(value) for row in rows for value in re.findall(
                r"rows: ([0-9.]+) ± [0-9.]+ ms TUI process", row)]
            self.assertEqual(len(values), 6, rows)
            for value in values:
                self.assertAlmostEqual(value, expected_ms, delta=.0051)

    def test_r10_mach_ticks_125_over_3(self):
        self.assert_r10_cpu({"cpu_total_us": 4_800_000, "time_fields": {
            "cpu_total_us": time_record("mach_ticks", "proc_pid_rusage fixture", **TIMEBASE)}}, 200)

    def test_r10_mach_ticks_one_to_one(self):
        self.assert_r10_cpu({"cpu_total_us": 200_000_000, "time_fields": {
            "cpu_total_us": time_record("mach_ticks", "proc_pid_rusage fixture",
                                        mach_timebase_numer=1, mach_timebase_denom=1)}}, 200)

    def test_r10_nanoseconds_are_not_converted_twice(self):
        self.assert_r10_cpu({"cpu_total_us": 200_000_000, "time_fields": {
            "cpu_total_us": time_record("nanoseconds", "converted helper fixture", **TIMEBASE)}}, 200)

    def test_r10_microseconds_ignore_misleading_name_and_timebase(self):
        self.assert_r10_cpu({"cpu_total_us": 200_000, "time_fields": {
            "cpu_total_us": time_record("microseconds", "getrusage fixture", **TIMEBASE)}}, 200)

    def test_r10_missing_or_invalid_provenance_is_unknown(self):
        records = [None, {}, time_record("mach_ticks", "historical collector"),
                   time_record("mach_ticks", "historical collector", mach_timebase_numer=125, mach_timebase_denom=0),
                   time_record("mach_ticks", "historical collector", mach_timebase_numer=-1, mach_timebase_denom=3),
                   time_record("mach_ticks", "", **TIMEBASE), time_record("unknown", "fixture")]
        for record in records:
            for helper_timebase in (TIMEBASE, None):
                with self.subTest(record=record, helper_timebase=helper_timebase):
                    sample = {"cpu_total_us": 4_800_000}
                    if record is not None:
                        sample["time_fields"] = {"cpu_total_us": record}
                    outputs = self.report(sample, helper_timebase=helper_timebase)
                for output in outputs:
                    rows = [line for line in output.splitlines() if line.startswith("| R10 |")]
                    self.assertEqual(len(rows), 3)
                    for row in rows:
                        self.assertEqual(row.split("|")[6].count("unit unknown (n=1)"), 2)

    def test_r10_record_does_not_require_a_helper_sidecar(self):
        sample = {"cpu_total_us": 4_800_000, "time_fields": {
            "cpu_total_us": time_record("mach_ticks", "proc_pid_rusage fixture", **TIMEBASE)}}
        for output in self.report(sample, helper_timebase=None):
            rows = [line for line in output.splitlines() if line.startswith("| R10 |")]
            self.assertEqual(len(rows), 3)
            for row in rows:
                self.assertEqual(row.split("|")[6].count("200.00 ± 0.00 ms TUI process"), 2)

    def test_helper_record_does_not_double_convert(self):
        from test_snapshot import FIELDS
        raw = ("# pid=1 start_ticks=1 capture_wall_ns=1 rss_bytes=1 footprint_bytes=1 "
               "user_cpu_ns=125000 system_cpu_ns=250000 cpu_unit=nanoseconds "
               "cpu_source=proc_pid_rusage(RUSAGE_INFO_V6) capture_wall_unit=nanoseconds "
               "capture_wall_source=clock_gettime(CLOCK_REALTIME) mach_timebase_numer=125 mach_timebase_denom=3\n"
               + FIELDS + "\n0x0\t1\t1\t1\t0\t1\t5\t5\t0\t1\t0\t/tmp/haiderd\n# end 1\n")
        helper = parse_regions(raw, Path("/tmp/haiderd"))
        self.assertEqual(snapshot_cpu_ms(helper), .375)
        self.assertEqual(Group([snapshot_cpu_ms(helper)]).format("ms", 3), "0.375 ± 0.000 ms (n=1)")
        for output in self.report({"cpu_total_us": 1}, helper=helper):
            rows = [line for line in output.splitlines() if line.startswith("| R1 |")]
            self.assertEqual(len(rows), 3)
            for row in rows:
                self.assertIn("0.38 ± 0.00 ms daemon lifetime", row)

    def test_untagged_helper_ticks_unavailable(self):
        old = {"rusage_v6": {"user_cpu_ns": 3000, "system_cpu_ns": 6000}}
        self.assertIsNone(snapshot_cpu_ms(old))

    def test_replay_wall_uses_recorded_sampling_interval(self):
        readings = [dict(pid=1, monotonic_ns=n, time_fields={
            "monotonic_ns": time_record("nanoseconds", "time.monotonic_ns")})
                    for n in (1_000_000, 6_500_000)]
        self.assertEqual(elapsed(readings), 5.5)
        del readings[0]["time_fields"]
        self.assertTrue(Group([readings]).map(elapsed).reason)

    def test_unit_conversion_does_not_depend_on_field_name(self):
        for unit, value in (("nanoseconds", 200_000_000), ("microseconds", 200_000),
                            ("milliseconds", 200), ("seconds", .2)):
            self.assertEqual(time_ms({"counter": value, "time_fields": {
                "counter": time_record(unit, "fixture")}}, "counter"), 200)

    def test_malformed_unit_records_remain_unknown(self):
        for fields in (None, [], "nanoseconds", {"counter": None}, {"counter": {"unit": []}},
                       {"counter": time_record("nanoseconds", " ")}):
            self.assertIsNone(time_ms({"counter": 200, "time_fields": fields}, "counter"))

    @unittest.skipUnless(sys.platform == "darwin", "native libproc sampler requires macOS")
    def test_sampler_records_time_units_for_both_processes(self):
        from measure import Sampler
        with Sampler(os.getpid(), os.getpid()) as sampler:
            deadline = time.monotonic() + 2
            while not sampler.samples and time.monotonic() < deadline:
                time.sleep(.002)
        self.assertTrue(sampler.samples)
        for sample in sampler.samples:
            for prefix in ("", "companion_"):
                self.assertTrue(sample[prefix + "program_before"])
                self.assertEqual(sample[prefix + "program_before"], sample[prefix + "program_after"])
            for key in ("monotonic_ns", "cpu_mach_ticks", "companion_cpu_mach_ticks", "pair_read_span_ns"):
                self.assertIsNotNone(time_ms(sample, key))
                self.assertTrue(sample["time_fields"][key]["source"])

    @unittest.skipUnless(sys.platform == "darwin", "native libproc/getrusage control requires macOS")
    def test_r10_live_collector_matches_getrusage_within_one_percent(self):
        spec = importlib.util.spec_from_file_location("footprint", HERE.parent / "client-footprint-budget.py")
        collector = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(collector)
        metrics = collector.DarwinProcessMetrics()
        before = metrics.read(os.getpid())
        start = resource.getrusage(resource.RUSAGE_SELF)
        deadline = time.process_time() + .3
        while time.process_time() < deadline:
            sum(range(1000))
        after = metrics.read(os.getpid())
        end = resource.getrusage(resource.RUSAGE_SELF)
        actual_ms = (end.ru_utime + end.ru_stime - start.ru_utime - start.ru_stime) * 1000
        for key in ("user_time_us", "system_time_us", "cpu_total_us", "task_user_time_us",
                    "task_system_time_us", "task_cpu_total_us"):
            record = after["time_fields"][key]
            self.assertEqual(record["unit"], "mach_ticks")
            self.assertTrue(record["source"])
            self.assertGreater(record["mach_timebase_numer"], 0)
            self.assertGreater(record["mach_timebase_denom"], 0)
        sample = {"cpu_total_us": after["cpu_total_us"] - before["cpu_total_us"],
                  "time_fields": after["time_fields"]}
        converted_ms = time_ms(sample, "cpu_total_us")
        self.assertAlmostEqual(converted_ms, actual_ms, delta=actual_ms * .01)
        for output in self.report(sample):
            values = [float(value) for row in output.splitlines() if row.startswith("| R10 |")
                      for value in re.findall(r"rows: ([0-9.]+) ± [0-9.]+ ms TUI process", row)]
            self.assertEqual(len(values), 6)
            for value in values:
                self.assertAlmostEqual(value, actual_ms, delta=actual_ms * .01)


if __name__ == "__main__":
    unittest.main()
