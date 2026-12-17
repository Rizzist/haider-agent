#!/usr/bin/env python3
"""Focused regression tests for the optional M1 region snapshot path."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock


PERF = Path(__file__).resolve().parent
SAMPLER_PATH = PERF / "m1-rss-sampler.py"
SPEC = importlib.util.spec_from_file_location("m1_rss_sampler", SAMPLER_PATH)
assert SPEC is not None and SPEC.loader is not None
SAMPLER = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = SAMPLER
with mock.patch.object(sys, "path", [str(PERF), *sys.path]):
    SPEC.loader.exec_module(SAMPLER)
    from m1_regions import peak_region_summary


def valid_snapshot(pid: int, *, legacy: bool = False) -> str:
    provenance = (
        " cpu_unit=nanoseconds cpu_source=proc_pid_rusage(RUSAGE_INFO_V6)"
        " capture_wall_unit=nanoseconds capture_wall_source=clock_gettime(CLOCK_REALTIME)"
        " mach_timebase_numer=125 mach_timebase_denom=3"
    )
    return (
        f"# pid={pid} capture_wall_ns=123 rss_bytes=16 footprint_bytes=16 "
        f"user_cpu_ns=1 system_cpu_ns=2{'' if legacy else provenance}\n"
        f"{SAMPLER.REGION_SNAPSHOT_HEADER}\n"
        "0x0000000000001000\t16384\t16384\t16384\t0\t16384\t3\t3\t1\t2\t0\t\n# end 1\n"
    )


class RegionSnapshotTests(unittest.TestCase):
    def test_text_metadata_and_legacy_counters(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "regions.tsv"
            for legacy in (True, False):
                header, rows = valid_snapshot(42, legacy=legacy).split("\n", 1)
                path.write_text(f"{header} future=abc=def revision=007\n{rows}")
                meta, error = SAMPLER.region_snapshot_metadata(path, 42)
                self.assertIsNone(error)
                self.assertEqual(meta["rss_bytes"], 16)
                self.assertEqual(meta["future"], "abc=def")
                self.assertEqual(meta["revision"], "007")
                if legacy:
                    self.assertNotIn("cpu_unit", meta)
                else:
                    self.assertEqual(meta["mach_timebase_denom"], 3)
                    self.assertEqual(meta["cpu_unit"], "nanoseconds")
                    self.assertEqual(meta["cpu_source"], "proc_pid_rusage(RUSAGE_INFO_V6)")
                    self.assertEqual(meta["capture_wall_unit"], "nanoseconds")
                    self.assertEqual(meta["capture_wall_source"], "clock_gettime(CLOCK_REALTIME)")

    def test_rejects_bad_counters_schema_and_duplicate_extensions(self):
        text = valid_snapshot(42)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "regions.tsv"
            for old, new in [
                ("capture_wall_unit=nanoseconds", "capture_wall_unit=milliseconds"),
                ("CLOCK_REALTIME", "CLOCK_MONOTONIC"), ("cpu_unit=nanoseconds", "cpu_unit=mach_ticks"),
                ("rss_bytes=16 ", ""), ("rss_bytes=16", "rss_bytes=1_6"),
                ("mach_timebase_denom=3", "mach_timebase_denom=3.0"),
                ("cpu_unit=nanoseconds", "cpu_unit="), ("pid=42", "pid=42 pid=42"),
                ("pid=42", "pid=42 cpu_source=x"), ("pid=42", "pid=42 new=1 new=x"),
                ("pid=42", "pid=42 malformed"), ("address", "addr"), ("\t16384", "\t?"),
            ]:
                with self.subTest(replacement=new):
                    path.write_text(text.replace(old, new, 1))
                    self.assertIsNotNone(SAMPLER.validate_region_snapshot(path, 42))

    def test_peak_checks_both_window_edges_pid_and_rows_before_ranking(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            self.assertEqual(peak_region_summary(run, 42, 123, 16), {})
            (run / "daemon-regions.tsv").touch()
            start, end = 123, 30_000_123
            for trigger, capture, pid, tail in [
                (start - 1, start, 42, ""), (end + 1, end, 42, ""),
                (start, start - 1, 42, ""), (end, end + 1, 42, ""),
                (start, start, 43, ""), (end, end, 42, "truncated\n"),
            ]:
                path = run / f"daemon-regions-{trigger}-99.tsv"
                path.write_text(valid_snapshot(pid).replace("=123 ", f"={capture} ") + tail)
                with self.assertRaisesRegex(SystemExit, "30ms"):
                    peak_region_summary(run, 42, start, 16)
                path.unlink()
            first = run / f"daemon-regions-{start}-999.tsv"
            last = run / f"daemon-regions-{end}-1.tsv"
            first.write_text(valid_snapshot(42))
            last.write_text(valid_snapshot(42).replace("=123 ", f"={end} "))
            self.assertEqual(peak_region_summary(run, 42, start, 16)["region_snapshot_source_file"], last.name)
            first.write_text(valid_snapshot(42).replace("rss_bytes=16", "rss_bytes=17"))
            self.assertEqual(peak_region_summary(run, 42, start, 16)["region_snapshot_source_file"], first.name)

    def test_validator_requires_schema_rows_and_exact_pid(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "regions.tsv"
            output.write_text(valid_snapshot(42), encoding="utf-8")
            self.assertIsNone(SAMPLER.validate_region_snapshot(output, 42))
            self.assertIn("pid=7", SAMPLER.validate_region_snapshot(output, 7))
            output.write_text(valid_snapshot(42) + "truncated\n", encoding="utf-8")
            self.assertIn("incomplete", SAMPLER.validate_region_snapshot(output, 42))
            output.write_text("", encoding="utf-8")
            self.assertIn("lacks", SAMPLER.validate_region_snapshot(output, 42))

    def test_exit_zero_empty_helper_is_rejected_and_removed(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "regions.tmp"
            error = SAMPLER.capture_region_snapshot(Path("/usr/bin/true"), 42, output)
            self.assertIn("lacks", error)
            self.assertFalse(output.exists())

    def test_nonzero_and_missing_helpers_are_bounded_failures(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "regions.tmp"
            error = SAMPLER.capture_region_snapshot(Path("/usr/bin/false"), 42, output)
            self.assertIn("status", error)
            self.assertFalse(output.exists())
            error = SAMPLER.capture_region_snapshot(
                Path(directory) / "missing-helper", 42, output
            )
            self.assertIn("execute", error)
            self.assertFalse(output.exists())

    def test_timeout_is_caught_and_partial_output_removed(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "regions.tmp"
            with mock.patch.object(
                SAMPLER.subprocess,
                "run",
                side_effect=subprocess.TimeoutExpired(["snapshot"], 5),
            ):
                error = SAMPLER.capture_region_snapshot(Path("snapshot"), 42, output)
            self.assertIn("execute", error)
            self.assertFalse(output.exists())


class PeakReaderTests(unittest.TestCase):
    def event_time(self, run: Path, pid: int) -> int | None:
        # Use an actual capture with enough samples on either side for the
        # pre-delta and end checks. Preserve the sampler timestamps verbatim.
        captures = sorted(run.glob("daemon-regions-*.tsv"))
        times = [int(path.stem.split("-")[2]) for path in captures]
        for path, trigger in zip(captures, times):
            item_ms = trigger // 1_000_000
            start = item_ms * 1_000_000
            if times[0] <= start - 55_000_000 and times[-1] >= start + 2_000_000:
                meta, error = SAMPLER.region_snapshot_metadata(path, pid)
                self.assertIsNone(error)
                if start <= meta["capture_wall_ns"] <= start + 30_000_000:
                    return item_ms
        return None

    def check_readers(self, run: Path, item_ms: int):
        # Supply only the large-reply events and proxy outcome. Both shell
        # functions still have to find the daemon and the peak themselves.
        reply = "x" * 1_114_112
        events = [
            (item_ms - 5, dict(type="item", event="delta", value=reply)),
            (item_ms, dict(type="item", event="completed", item=dict(item="agent_message", text=reply))),
            (item_ms + 2, dict(type="run_state", state="done", padding=reply)),
        ]
        (run / "m1-case.jsonl").write_text("".join(
            json.dumps(dict(committed_at_ms=t, payload=payload)) + "\n" for t, payload in events
        ))
        (run / "proxy-result.json").write_text(json.dumps(
            dict(request_count=2, paths=["/v1/chat/completions"] * 2)
        ))
        for script in (PERF / "m1-peak-case.sh", PERF / "rss-census/m1-peak-memory.sh"):
            with self.subTest(script=script.name):
                peak = run / "daemon-regions-peak.tsv"
                peak.unlink(missing_ok=True)
                source = script.read_text()
                function = source[source.index("analyze_run() {"):source.index("run_once() {")]
                result = subprocess.run(
                    ["/bin/sh", "-ec", 'REPO_ROOT=$1\n' + function + '\nanalyze_run "$2" 0',
                     str(script), str(PERF.parents[1]), str(run)],
                    cwd=run, capture_output=True, text=True, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                summary = json.loads(result.stdout)
                self.assertEqual(peak.read_bytes(), (run / summary["region_snapshot_source_file"]).read_bytes())
                for key in ("region_snapshot_trigger_wall_ns", "region_snapshot_capture_wall_ns"):
                    self.assertIn(summary[key] - item_ms * 1_000_000, range(30_000_001))

    def test_both_readers_accept_old_and_extended_headers(self):
        header, rows = valid_snapshot(42).split("\n", 1)
        old, fields = header.split(" cpu_unit=", 1)
        variants = [old, header, header + " extra=value"]
        variants += [f"{old} {field}" for field in ("cpu_unit=" + fields).split()]
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            (run / "m1-rss.tsv").write_text(
                "wall_ns\tmono_ns\tpid\tlabel\trss_bytes\n"
                "1000000\t1\t42\thaiderd\t8\n100000000\t2\t42\thaiderd\t16\n"
                "103000000\t3\t42\thaiderd\t8\n100000000\t2\t41\thaider\t8\n"
            )
            for variant in variants:
                with self.subTest(header=variant):
                    text = variant.replace("=123 ", "=100000000 ") + "\n" + rows
                    (run / "daemon-regions.tsv").write_text(text)
                    (run / "daemon-regions-100000000-16.tsv").write_text(text)
                    self.check_readers(run, 100)

    @unittest.skipUnless(sys.platform == "darwin", "native libproc helper requires macOS")
    def test_native_helper_through_sampler_and_both_readers(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            helper = run / "region-snapshot"
            subprocess.run(["clang", "-Wall", "-Wextra", "-Werror",
                            str(PERF / "darwin-region-snapshot.c"), "-o", str(helper)], check=True)
            pidfile, stop = run / "root.pid", run / "stop"
            region = run / "daemon-regions.tsv"
            # Hold both fixture processes until the sampler has stopped.
            fixture = """
import os, pathlib, subprocess, sys
with subprocess.Popen([sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE) as child:
    pathlib.Path("child.pid").write_text(str(child.pid))
    pathlib.Path(sys.argv[1]).write_text(str(os.getpid()))
    sys.stdin.read()
    child.communicate()
"""
            with subprocess.Popen([sys.executable, "-c", fixture, str(pidfile)], cwd=run, stdin=subprocess.PIPE) as root:
                with subprocess.Popen([
                    sys.executable, str(SAMPLER_PATH), "--output", str(run / "m1-rss.tsv"),
                    "--root-pid-file", str(pidfile), "--stop-file", str(stop),
                    "--label-all-descendants-as-daemon", "--require-daemon",
                    "--region-snapshot-tool", str(helper), "--region-snapshot-output", str(region),
                ]) as sampler:
                    try:
                        deadline = time.monotonic() + 10
                        item_ms = None
                        while sampler.poll() is None and time.monotonic() < deadline:
                            if region.exists():
                                item_ms = self.event_time(run, int((run / "child.pid").read_text()))
                                if item_ms is not None:
                                    break
                            time.sleep(.01)
                    finally:
                        stop.touch()
                        sampler.wait(timeout=10)
                root.communicate(timeout=10)
            self.assertEqual(root.returncode, 0)
            self.assertEqual(sampler.returncode, 0)
            self.assertIn(" cpu_unit=nanoseconds ", region.read_text().splitlines()[0])
            self.assertIsNotNone(item_ms, "no in-window capture bracketed by daemon samples")
            self.check_readers(run, item_ms)


if __name__ == "__main__":
    unittest.main()
