"""The collector owns the plan. A raw edit can only remove measurements."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import random
import sys
import tempfile
import unittest
from unittest.mock import patch

import ab_materialize
import ab_report
import attribution_table
import materialize
import measurements as m
import reconcile
import report_table
from test_measurements import burst, snap, r8_run
from time_units import time_record

SHA = "d" * 64
BUILDS = dict.fromkeys(("haider", "haiderd", "haider-tui"), SHA)


def stream(pid=42):
    return [dict(pid=pid, start_ticks=1, monotonic_ns=i, rss_bytes=2**20, footprint_bytes=1024,
                 time_fields={"monotonic_ns": time_record("nanoseconds", "time.monotonic_ns")})
            for i in (0, 5_500_000)]


def width(w):
    return dict(r8_run(w), toggle={}, turns=[
        dict(command_id=f"r8-turn-{i}", session_id=str(i), done=True, idle=True,
             submitted=dict(session_id=str(i), run_id=f"run-{i}")) for i in range(w)],
        native_closes=[dict(closed_session_id=str(i)) for i in range(w)],
        turn_self_cpu_ms=8.5, turn_reaped_children_cpu_ms=1)


class SourceTests(unittest.TestCase):
    def test_run_field(self):
        from run_seal import repetitions
        for ids in ((1, 1), (2, 2), (1, 3), (2, None), (2, 1)):
            rows = [{"run": i} if i else {} for i in ids]
            actual = list(repetitions({"samples": rows}, "tui", 2, [None]))
            self.assertEqual(all(r["status"] == "ok" for r in actual), ids == (2, 1))

    def test_stream(self):
        for edit in (dict(pid=7), dict(monotonic_ns=0),
                     dict(time_fields={"monotonic_ns": time_record("nanoseconds", "CLOCK_REALTIME")}),
                     dict(time_fields={"monotonic_ns": time_record("microseconds", "time.monotonic_ns")})):
            start, end = stream()
            end.update(edit)
            self.assertTrue(m.Group([[start, end]]).map(m.elapsed).reason, edit)
        a, b = stream()
        for samples in ([a], [a, b, dict(a, monotonic_ns=2)]):
            self.assertTrue(m.Group([samples]).map(m.elapsed).reason)
        self.assertEqual(m.elapsed(stream()), 5.5)

    def test_clock_pair(self):
        for change in (dict(pid=99), dict(user_cpu_ns=0, system_cpu_ns=50_000_000)):
            run = burst()
            for s in run["snapshots"].values():
                s["rusage_v6"]["pid"] = 42
            run["snapshots"]["5"]["rusage_v6"].update(change)
            cpu, _ = m.Burst(m.Group([run]), {"sessions_per_burst": 60}).timing("5")
            self.assertIn("unavailable", cpu.format("ms"))

    def test_units(self):
        u = snap()["rusage_v6"]
        u["cpu_unit"] = "microseconds"
        self.assertIsNone(m.time_ms(u, "user_cpu_ns"))

    def test_turn_and_close(self):
        for key in ("turns", "native_closes"):
            r = width(2)
            r[key][1] = r[key][0]
            self.assertTrue(m.Group([r]).map(m.width_turns).reason)

    def test_total(self):
        r = dict(width(2), turn_cpu_ms=0)
        data = type("Data", (), {"widths": {2: m.Group([r])}})()
        cpu, wall = report_table.timing(data, "R8")
        self.assertIn("unavailable", cpu)
        self.assertIn("12.00", wall)

    def test_integer_median(self):
        top = 2**64 - 1
        self.assertEqual(materialize.middle([top, top]), (top, 0))

    def test_range(self):
        r = burst()
        for t, n in zip(r["turns"], (10**308, 10**308, 0.5)):
            t["client_cpu_ms"] = n
        cpu, wall = m.Burst(m.Group([r]), {"sessions_per_burst": 60}).timing("0")
        self.assertIn("unavailable", cpu.format("ms"))
        self.assertIn("3000.00", wall.format("ms"))

    def test_duplicate_key(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "doc"
            p.write_text('{"a":[{"b":1,"\\u0062":2}]}')
            self.assertIsNone(m.read_json(p))

    def test_duplicate_build_identity(self):
        import compare_builds
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "identity.json"
            f.write_text('{"builds": {}, "builds": {}}')
            with patch.object(sys, "argv", ["compare", "--identity", str(f), "--output", d]):
                with self.assertRaisesRegex(ValueError, "repeated JSON key"):
                    compare_builds.main()


class SealedReports:
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def collect(self, replay_peak=2**20, prepare=None):
        from run_seal import Collection, SCHEMA
        c = Collection(self.root)
        from collect import layouts
        from conformance_rounds import LARGE, NO_TOOL
        from run_seal import STREAM
        from test_live_tui_report import complete
        for arm in (*m.VERSIONS, *m.ARMS):
            toggles = m.ARMS.get(arm, {})
            for scenario, relative, size, paired in layouts(arm):
                p = self.root / relative
                p.parent.mkdir(parents=True, exist_ok=True)
                payload = dict(schema=SCHEMA[scenario], repeats=1, hashes_unchanged=True,
                               sha256_before=SHA, sha256_after=SHA)
                if scenario == "warm":
                    payload.update(rows=[burst()], toggles=toggles, sessions_per_burst=60)
                elif scenario == "r8":
                    payload.update(runs=[dict(width(w), toggle=toggles, turn_cpu_ms=w+1,
                                              turn_self_cpu_ms=w) for w in m.WIDTHS])
                elif scenario == "r1":
                    payload.update(binary_hashes_before=BUILDS, binary_hashes_after=BUILDS, contender=arm,
                                   runs=[dict(pid=42, repeat=1, samples=stream(), snapshots={"2s": snap(2), "10s": snap(10)})])
                elif scenario == "r2":
                    payload.update(mode="one-shot", parameters=dict(measured=1), failures=[],
                                   binaries={k:dict(sha256=v) for k,v in BUILDS.items()},
                                   samples=[dict(index=1, terminal_kind="done", process_tree_cpu_ms=7, wall_ms=12,
                                                 client_peak_rss_kib=20, daemon_peak_rss_kib=30, combined_peak_rss_kib=40)])
                elif scenario == "conformance":
                    def case(k):
                        return dict(name=k, status="PASS", evidence=dict(peak_rss_bytes=20000,
                                    cpu_total_ms=17.5, harness_wall_ms=10.5))
                    payload.update(original_sha256_before=SHA, original_sha256_after=SHA,
                                   expected_rounds=1, rounds=[dict(round=0, large_reply=case(LARGE),
                                                                 no_tool={k: case(k) for k in NO_TOOL})])
                elif scenario == "tui":
                    path = p.parent / "run-1" / STREAM
                    path.parent.mkdir()
                    samples = stream()
                    samples[0]["rss_bytes"] = replay_peak
                    path.write_text(json.dumps(samples))
                    payload.update(runs=1, samples=[dict(pid=42, start_ticks=1, run=1, tui_replay_rows=size, tui_sha256=SHA,
                        cpu_total_us=size, time_fields={"cpu_total_us": time_record("microseconds","fixture")},
                        resident_bytes=16384, phys_footprint_bytes=8192, rss_census_samples_path=str(path))])
                else:
                    samples = stream()
                    samples[-1]["monotonic_ns"] = 2_000_000_000
                    for sample in samples:
                        sample.update(program_before="/bin/haider-tui", program_after="/bin/haider-tui",
                                      companion_program_before="/bin/haiderd", companion_program_after="/bin/haiderd",
                                      companion_pid=43, companion_start_ticks=2, companion_rss_bytes=4096, combined_rss_bytes=2**20+4096,
                                      companion_footprint_bytes=1024, combined_footprint_bytes=2048,
                                      pair_read_span_ns=5, cpu_mach_ticks=42)
                        sample["time_fields"]["cpu_mach_ticks"] = time_record("nanoseconds", "fixture")
                    row = dict(daemon_pid=43, tui=dict(pid=42, companion_pid=43, samples=samples,
                               program="/bin/haider-tui", companion_program="/bin/haiderd", painted_monotonic_ns=0,
                               settled=snap(), daemon_settled=snap()), png=dict(bytes=49172))
                    complete(row, scenario, 1)
                    turns = row["turns"] if scenario == "r9" else [row["turn"]]
                    for t in turns:
                        t["client_tree_cpu_ms"] = 1
                    row["workload_timing"] = dict(cli_turn_tree_cpu_ms=len(turns), tui_tree_cpu_ms=2,
                         daemon_lifetime_tree_cpu_ms=10, product_cpu_ms=len(turns)+12, wall_ms=28)
                    payload.update(daemon_sha256_before=SHA, daemon_sha256_after=SHA,rows=[row])
                n = prepare(payload, scenario, arm, size, p.parent) if prepare else 1
                p.write_text(json.dumps(payload))
                c.record(p, scenario, arm, BUILDS, n, size=size, paired=paired)
        c.finish()

    def render(self, instrumentation=False):
        from run_seal import save_output
        result = {}
        for ab, producer, reporter in ((False, materialize, report_table), (True, ab_materialize, ab_report)):
            doc = (producer.materialize(self.root, self.root / "False.json") if ab and instrumentation
                   else producer.materialize(self.root))
            path = self.root / f"{ab}.json"
            save_output(path, doc)
            for mod in (reporter, attribution_table, reconcile):
                out = io.StringIO()
                with patch.object(sys, "argv", ["report", str(path)]), redirect_stdout(out):
                    self.assertFalse(mod.main())
                result[ab, mod] = out.getvalue()
        return result


class SealedTests(SealedReports, unittest.TestCase):
    def test_random_raw_changes(self):
        self.collect()
        from run_seal import SEAL
        files = sorted(path for path in self.root.rglob("*.json") if path.name != SEAL)
        self.assertEqual(len(materialize.materialize(self.root)["cells"]), 237)
        self.assertEqual(len(ab_materialize.materialize(self.root)["cells"]), 132)
        original = self.render()
        rng = random.Random(973)
        for operation in rng.sample(["copy", "swap", "cut", "edit", "delete", "rename"] * 4, 24):
            a, b = rng.sample(files, 2)
            x, y = a.read_bytes(), b.read_bytes()
            with self.subTest(operation=operation, path=a):
                if operation in ("swap", "copy"):
                    a.write_bytes(y)
                    if operation == "swap":
                        b.write_bytes(x)
                elif operation == "cut":
                    a.write_bytes(x[:rng.randrange(len(x))])
                elif operation == "edit":
                    import re
                    a.write_bytes(re.sub(rb'("(?:turn_wall_ns|client_cpu_ms|process_tree_cpu_ms|cpu_total_ms|cpu_total_us|rss_bytes)": )\d+', rb'\g<1>123456789', x))
                    self.assertNotEqual(a.read_bytes(), x)
                elif operation == "rename":
                    a.rename(a.with_suffix(".moved"))
                else:
                    a.unlink()
                try:
                    reports = self.render()
                    for ab in (True, False):
                        mod = ab_report if ab else report_table
                        before, after = [r[ab, mod].splitlines() for r in (original, reports)]
                        self.assertEqual(len(before), len(after))
                        for old, new in zip(before, after):
                            self.assertEqual(old.count("|"), new.count("|"))
                            for prev, now in zip(old.split("|"), new.split("|")):
                                self.assertEqual(prev.count("; "), now.count("; "))
                                for a1, a2 in zip(prev.split("; "), now.split("; ")):
                                    if a1 != a2:
                                        self.assertIn("unavailable", a2)
                        for line in reports[ab, attribution_table].splitlines():
                            if line.startswith("|") and "unavailable" not in line:
                                self.assertIn(line, original[ab, attribution_table])
                finally:
                    a.write_bytes(x)
                    b.write_bytes(y)
                    a.with_suffix(".moved").unlink(missing_ok=True)

    def test_role_not_path(self):
        from run_seal import Collection, SCHEMA
        c = Collection(self.root)
        path = self.root / "r8-971-n5" / "report.json"
        path.parent.mkdir()
        path.write_text(json.dumps(dict(schema=SCHEMA["warm"], repeats=1, sessions_per_burst=60,
            toggles={}, rows=[burst()], sha256_before=SHA, sha256_after=SHA, hashes_unchanged=True)))
        c.record(path, "warm", "973", BUILDS, 1)
        c.finish()
        doc = materialize.materialize(self.root)
        self.assertIn("423.00", doc["timing"]["973"]["R4"][0])
        self.assertIn("unavailable", doc["timing"]["971"]["R4"][0])

    def test_same_size_edit_and_unlisted_stream(self):
        self.collect()
        p = self.root / "tui-973-1000/run-1/rss-census-samples.json"
        p.with_name("unused.json").write_bytes(p.read_bytes())
        p.write_bytes(p.read_bytes().replace(b"5500000", b"9500000"))
        cpu, wall = materialize.materialize(self.root)["timing"]["973"]["R10"]
        self.assertIn("file does not match its seal", wall)
        self.assertIn("50000 rows: 5.50", wall)
        self.assertIn("1000 rows: 1.00", cpu)
        self.assertIn("unavailable: file does not match its seal", self.render()[False, attribution_table])

    def test_attribution_uses_exact_bytes(self):
        self.collect(replay_peak=2**64 - 1000)
        text = self.render()[False, attribution_table]
        self.assertIn("R10-973-tui-1000-rows-rss_peak_bytes | +17592186044415.999", text)

    def test_output_hash_required_everywhere(self):
        from run_seal import SEAL, save_output
        self.collect()
        for ab, producer, reporter in ((False, materialize, report_table), (True, ab_materialize, ab_report)):
            path = self.root / "table.json"
            save_output(path, producer.materialize(self.root))
            for bad in (path, self.root / SEAL):
                data = bad.read_bytes()
                bad.write_bytes(data + b" ")
                for mod in (reporter, attribution_table, reconcile):
                    with patch.object(sys, "argv", ["report", str(path)]), self.assertRaisesRegex(SystemExit, "hash mismatch"):
                        mod.main()
                if not ab:
                    with self.assertRaises(SystemExit):
                        ab_materialize.materialize(self.root, path)
                bad.write_bytes(data)

    def test_archive_only_by_explicit_import(self):
        from collect import archive
        from run_seal import WARNING
        with self.assertRaisesRegex(SystemExit, "after-the-fact"):
            materialize.materialize(self.root)
        with redirect_stdout(io.StringIO()):
            archive(self.root)
        for text in self.render().values():
            self.assertEqual(text.splitlines()[0], WARNING)

    def test_seal_records_all_attempts(self):
        from run_seal import Collection, SEAL, SCHEMA
        c = Collection(self.root)
        path = self.root / "report.json"
        runs = [dict(width(2), repeat=i, outcome="FAIL" if i == 2 else "PASS") for i in [1, 1, 2, 4]]
        path.write_text(json.dumps(dict(schema=SCHEMA["r8"], repeats=4, runs=runs,
                                       sha256_before=SHA, sha256_after=SHA, hashes_unchanged=True)))
        self.assertFalse(c.record(path, "r8", "973", BUILDS, 4, widths=[2]))
        c.finish()
        plan = json.loads((self.root / SEAL).read_text())["plan"][0]
        self.assertEqual([o["status"] for o in plan["observations"]], ["repeated", "failed", "missing", "ok"])
        self.assertIn("repeated repetition", materialize.materialize(self.root)["timing"]["973"]["R8"][0])


class ArithmeticTests(unittest.TestCase):
    def test_exact_absolute_clock_subtraction_and_zero_cpu(self):
        a = snap()["rusage_v6"]
        a["capture_wall_ns"] = 1797476866000000000
        for ns, printed in ((5000004999, "5000.00"), (5000005001, "5000.01")):
            b = dict(a, capture_wall_ns=a["capture_wall_ns"] + ns)
            wall, cpu = m.interval(a, b, "capture_wall_ns", m.CPU_KEYS[:2])
            self.assertEqual(m.fixed(wall), printed)
            self.assertEqual(sum(cpu), 0)

    def test_impossible_peak_and_partial_totals(self):
        pair = dict(client_peak_rss_kib=20, daemon_peak_rss_kib=30, combined_peak_rss_kib=40)
        self.assertEqual(m.combined(pair, "combined_peak_rss_kib"), 40)
        pair["combined_peak_rss_kib"] = 81920
        with self.assertRaises(m.Unavailable):
            m.combined(pair, "combined_peak_rss_kib")
        timing = dict(cli_turn_tree_cpu_ms=3, tui_tree_cpu_ms=2, daemon_lifetime_tree_cpu_ms=10.5,
                      product_cpu_ms=15.5)
        item = dict(turns=[dict(client_tree_cpu_ms=1)] * 3, workload_timing=timing)
        self.assertEqual(m.live_cpu(item), 15.5)
        for key in ("product_cpu_ms", "cli_turn_tree_cpu_ms", "tui_tree_cpu_ms"):
            with self.assertRaises(m.Unavailable):
                m.live_cpu(dict(item, workload_timing=dict(timing, **{key: 1.5})))
