"""Cross-report checks at the boundaries between collectors and readers."""

from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from run_seal import Collection, SEAL, save_output, SCHEMA
from collect import layouts
from measurements import ARMS, VERSIONS, snapshot_cpu_ms
import ab_materialize
import ab_report
import conformance_rounds
from final_checks import EXPECTED
import materialize
import report_table
from test_live_tui_report import observation
from test_report_isolation import clock, snapshot
from test_snapshot import FIELDS
from snapshot import parse_regions
from time_units import time_record

HASHES = EXPECTED["971"]
HASH = HASHES["haiderd"]
IDENTITY = dict(sha256_before=HASH, sha256_after=HASH, hashes_unchanged=True)
OFFSETS = (0, 4.5, 5, 6, 15, 60)


def snap(offset=0):
    usage = snapshot(offset)["rusage_v6"]
    usage.update(pid=42, rss_bytes=16384, footprint_bytes=8192)
    return dict(capture_start_s=offset, actual_offset_s=offset+.001, timer_side_valid=True, rusage_v6=usage, private_components_bytes=dict(malloc=8192),
                region_resident_sum_bytes=16384, malloc_tags_resident_bytes={})


def warm_turn(i):
    samples = [dict(pid=43, companion_pid=42, monotonic_ns=t, program_before="/bin/haider",
                    program_after="/bin/haider", companion_program_before="/bin/haiderd",
                    companion_program_after="/bin/haiderd", rss_kib=c, companion_rss_kib=d)
               for t, c, d in ((0, 20, 35), (100_000_000, 10, 40))]
    return dict(daemon_pid=42, index=i, session_id=str(i), client_cpu_ms=7, client_peak_rss_kib=20,
                daemon_peak_rss_kib=40, combined_simultaneous_peak_rss_kib=55,
                pid=43, program="/bin/haider", companion_program="/bin/haiderd", samples=samples,
                started_monotonic_ns=0, ended_monotonic_ns=100_000_000)


def burst(count=60):
    return dict(pid=42, repeat=1, burst_duration_s=3, distinct_sessions=count,
                turns=[warm_turn(i) for i in range(count)], snapshots={str(t): snap(t) for t in OFFSETS})


def r8_run(width):
    return dict(pid=42, width=width, repeat=1, turn_wall_ns=12_000_000, turn_cpu_ms=9.5,
                turn_self_cpu_ms=9, turn_reaped_children_cpu_ms=.5,
                turns=[dict(session_id=str(i), done=True, idle=True, command_id=f"r8-turn-{i}",
                            submitted=dict(session_id=str(i), run_id=str(i))) for i in range(width)],
                native_closes=[dict(closed_session_id=str(i)) for i in range(width)],
                post_turn=snap(), post_close=snap(), peak_rss_bytes=16384,
                samples=[snap()["rusage_v6"]])


class Measurements(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.cells = self.write("cells.json", {"cells": []})
        self.write("r1-971-n5/report.json", dict(
            binary_hashes_before=HASHES, binary_hashes_after=HASHES, hashes_unchanged=True,
            runs=[dict(pid=42, snapshots={"2s": snap(2), "10s": snap(10)}, samples=[
                dict(clock(i), rss_bytes=16384, footprint_bytes=8192) for i in (0, 100)])]))
        self.write("r2-971.json", dict(binaries={k: {"sha256": v} for k, v in HASHES.items()}, samples=[dict(client_peak_rss_kib=10, daemon_peak_rss_kib=10,
                                                   combined_peak_rss_kib=20, process_tree_cpu_ms=1, wall_ms=2)]))
        self.warm = dict(IDENTITY, repeats=1, sessions_per_burst=60, rows=[burst()])
        self.run = self.warm["rows"][0]

    def write(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        scenario = name.split("-")[0]
        if name.endswith("/warm/report.json"):
            scenario = "warm"
        if name.endswith("/r8/report.json"):
            scenario = "r8"
        if scenario in SCHEMA and isinstance(data, dict):
            data.update(schema=SCHEMA[scenario])
            if scenario == "r1":
                data.update(contender="971", repeats=1)
                data["runs"][0].update(repeat=1)
            if scenario == "r2":
                data.update(mode="one-shot", parameters=dict(measured=1), failures=[])
                data["samples"][0].update(index=1, terminal_kind="done")
            if scenario == "warm":
                data.update(repeats=1)
                data.setdefault("toggles", {})
            if scenario in ("r9", "r11", "r8"):
                data.update(repeats=1)
                if "rows" in data:
                    from test_live_tui_report import complete
                    complete(data["rows"][0], scenario, 1)
        path.write_text(json.dumps(data))
        return path

    def seal(self):
        (self.root / SEAL).unlink(missing_ok=True)
        c = Collection(self.root)
        for arm in (*VERSIONS, *ARMS):
            for name, rel, size, paired in layouts(arm):
                path = self.root / rel
                if path.exists():
                    c.record(path, name, arm, HASHES, None, size=size, paired=paired)
        c.finish()

    def render(self, ab=False):
        self.seal()
        data = (ab_materialize if ab else materialize).materialize(self.root)
        save_output(self.cells, data)
        output = io.StringIO()
        with patch.object(sys, "argv", ["report", str(self.cells)]), redirect_stdout(output):
            (ab_report if ab else report_table).main()
        rows = [s.split("|")[1:-1] for s in output.getvalue().splitlines()[2:] if s.startswith("| ") and not s.startswith("| Arm ")]
        self.assertEqual(len(rows), 40 if ab else 33)
        return {(r[0].strip(), r[1].strip()): [c.strip() for c in r[2:]] for r in rows}

    def materialize(self):
        self.seal()
        result = materialize.materialize(self.root)
        self.write("cells.json", result)
        return {c["id"] for c in result["cells"]}

    def test_01_incomplete_round_keeps_independent_peaks(self):
        case = dict(evidence=dict(peak_rss_bytes=16384, cpu_total_ms=1, harness_wall_ms=1), status="PASS")
        good = dict(large_reply=dict(case, name=conformance_rounds.LARGE), no_tool={k:dict(case, name=k) for k in conformance_rounds.NO_TOOL})
        for bad in [dict(large_reply=dict(status="MISSING")), dict(good, large_reply=dict(status="MISSING")),
                    dict(good, no_tool={})]:
            for rounds in ([good, bad], [bad, good]):
                with self.subTest(bad=list(bad), first=rounds[0] is bad):
                    self.write("conformance-971-good/report.json", dict(
                        original_sha256_after=HASHES["haider"], original_sha256_before=HASHES["haider"], hashes_unchanged=True,
                        rounds=[dict(r, round=i) for i,r in enumerate(rounds)], expected_rounds=2))
                    ids = self.materialize()
                    self.assertIn("R2-971-combined-rss_peak_bytes", ids)
                    self.assertEqual("R3-971-client-rss_peak_bytes" in ids, bad["large_reply"] == good["large_reply"])
                    self.assertEqual(sum("conformance" in i for i in ids), len(bad.get("no_tool", {})))
                    if bad["large_reply"] != good["large_reply"]:
                        self.assertIn("unavailable", self.render()["R3", "971"][0])

    def replay(self, count, value, clocks):
        path = self.write(f"tui-971-{count}/run-1/rss-census-samples.json", list(map(clock, clocks)))
        self.write(f"tui-971-{count}/summary.json", dict(
            sha256_before=HASHES["haider-tui"], sha256_after=HASHES["haider-tui"], hashes_unchanged=True,
            runs=1, samples=[dict(pid=42, start_ticks=1, run=1, cpu_total_us=value, time_fields={"cpu_total_us": time_record("milliseconds", "fixture")},
                 rss_census_samples_path=str(path), tui_replay_rows=count, tui_sha256=HASHES["haider-tui"])]))

    def test_02_sizes_survive_separately_and_use_their_own_counters(self):
        for size in (1000, 50000):
            self.replay(size, size / 5, (0, 5_500_000))
            cpu, wall = self.render()["R10", "971"][-2:]
            self.assertIn(f"{size} rows: {size/5:.2f} ±", cpu)
            self.assertIn("5.50 ±", wall)
            self.assertIn("unavailable", cpu)
            (self.root / f"tui-971-{size}/summary.json").unlink()
        self.replay(1000, 10, (0, 1000000))
        self.replay(50000, 50, (0, 5000000))
        cpu, wall = self.render()["R10", "971"][-2:]
        self.assertIn("50000 rows: 50.00 ±", cpu)
        self.assertIn("50000 rows: 5.00 ±", wall)

    def test_02_single_clock_is_not_an_interval(self):
        for row in ("r9", "r11"):
            run = observation()
            run["tui"]["samples"].pop(0)
            self.write(f"{row}-971-n5/report.json", dict(rows=[run], sha256_before=HASHES["haider-tui"],
                       sha256_after=HASHES["haider-tui"], hashes_unchanged=True,
                       daemon_sha256_before=HASH, daemon_sha256_after=HASH))
        for size in (1000, 50000):
            self.replay(size, 200, [42])
        result = self.render()
        for row in ("R9", "R10", "R11"):
            cpu, wall = result[row, "971"][-2:]
            self.assertIn("200.00 ±" if row == "R10" else "missed sampling window", cpu)
            self.assertIn("unavailable", wall)
            self.assertNotIn("0.00 ±", wall)

    def test_03_short_or_duplicate_burst_has_no_total_or_peak(self):
        for damage in ("short", "index", "session_id", "distinct_sessions"):
            row = self.warm["rows"][0] = burst()
            if damage == "short":
                row["turns"].pop()
            elif damage == "distinct_sessions":
                row[damage] -= 1
            else:
                row["turns"][-1][damage] = row["turns"][0][damage]
            self.write("warm-971-n5/report.json", self.warm)
            with self.subTest(damage=damage):
                result = self.render()
                self.assertIn("unavailable", result["R4", "971"][3])
                self.assertIn("failed repetition", result["R4", "971"][4])
                self.assertIn("failed repetition", result["R5", "971"][3])
                self.assertNotIn("R4-971-daemon-rss_peak_bytes", self.materialize())

    def test_04_damaged_modern_is_never_legacy(self):
        ratio = dict(mach_timebase_numer=125, mach_timebase_denom=3)
        for extra in [ratio, dict(time_fields={}), dict(cpu_unit="nanoseconds"), dict(ratio, time_fields={})]:
            usage = dict(user_cpu_ns=10000000, system_cpu_ns=20000000, **extra)
            with self.subTest(extra=extra):
                self.assertIsNone(snapshot_cpu_ms(dict(rusage_v6=usage)))

    def test_05_reaped_children_once_and_label_historical_data(self):
        raw = ("# pid=42 start_ticks=1 capture_wall_ns=1 rss_bytes=16 footprint_bytes=8 user_cpu_ns=10000000 "
               "system_cpu_ns=20000000 child_user_cpu_ns=3000000 child_system_cpu_ns=1000000 "
               "cpu_unit=nanoseconds cpu_source=proc_pid_rusage(RUSAGE_INFO_V6) capture_wall_unit=nanoseconds "
               "capture_wall_source=clock_gettime(CLOCK_REALTIME)\n" + FIELDS + "\n0x0\t16\t16\t8\t8\t0\t5\t5\t0\t1\t0\t/haiderd\n# end 1\n")
        helper = parse_regions(raw, self.root)
        self.assertEqual(snapshot_cpu_ms(helper), 34)
        row = burst()
        row["snapshots"]["0"].update(helper)
        self.write("warm-971-n5/report.json", dict(IDENTITY, sessions_per_burst=60, rows=[row]))
        self.assertIn("454.00 ±", self.render()["R4", "971"][3])
        self.write("warm-971-n5/report.json", self.warm)
        self.assertIn("daemon only", self.render()["R4", "971"][3])

    def test_07_mixed_build_cannot_borrow_idle_identity(self):
        self.warm.update(sha256_after="b"*64, sha256_before="b"*64)
        self.write("warm-971-n5/report.json", self.warm)
        self.assertNotIn("R4-971-daemon-rss_peak_bytes", self.materialize())
        self.assertIn("hash", self.render()["R4", "971"][3])

    def matrix(self):
        arms = {}
        for cap in (16, 8):
            for mode in ("retain", "evict"):
                name = f"cap{cap}-{mode}"
                toggles = {"HAIDER_RSS_CENSUS_PROMPT_CAP": str(cap),
                           "HAIDER_RSS_CENSUS_IDLE_EVICT": str(int(mode == "evict"))}
                arms[name] = dict(toggles=toggles)
                self.write(name + "/warm/report.json", dict(self.warm, toggles=toggles))
                runs = [dict(r8_run(w), toggle=toggles) for w in (1, 2, 4, 8)]
                self.write(name + "/r8/report.json", dict(IDENTITY, runs=runs))
        self.write("summary.json", dict(arms=arms, hashes_unchanged=True, repeats_per_arm=1,
                                        feature_build_haiderd_sha256=HASH, feature_build_haiderd_sha256_after=HASH))

    def test_07_wrong_arm_and_repeated_width(self):
        self.matrix()
        path = self.root / "cap8-retain/r8/report.json"
        data = json.loads(path.read_text())
        data["runs"][0]["toggle"]["HAIDER_RSS_CENSUS_PROMPT_CAP"] = "16"
        data["runs"][2]["width"] = 2
        path.write_text(json.dumps(data))
        result = self.render(ab=True)
        for width in (1, 2, 4):
            self.assertIn("unavailable", result["cap8-retain", f"R8 width {width}"][3])
        self.assertIn("12.000 ±", result["cap8-retain", "R8 width 8"][4])

    def test_09_one_missing_ab_snapshot_keeps_40_rows(self):
        self.matrix()
        path = self.root / "cap16-retain/warm/report.json"
        row = json.loads(path.read_text())
        del row["rows"][0]["snapshots"]["5"]
        path.write_text(json.dumps(row))
        result = self.render(ab=True)
        self.assertIn("unavailable", result["cap16-retain", "R5 +5s"][1])
        for arm in ("cap16-retain", "cap16-evict", "cap8-retain", "cap8-evict"):
            self.assertIn("12.000 ±", result[arm, "R8 width 8"][4])
            self.assertIn("423.000 ±", result[arm, "R4 +0s"][3])

    def test_10_deep_optional_document(self):
        (self.root / "r2-971.json").write_text('{"extra":' + "[" * 10000 + "]" * 10000 + "}")
        self.assertIn("unavailable", self.render()["R2", "971"][3])

    def test_14_late_before_release_sample_is_invalid(self):
        self.run["snapshots"]["4.5"].update(capture_start_s=5.1, actual_offset_s=5.2)
        self.write("warm-971-n5/report.json", self.warm)
        ids = self.materialize()
        self.assertNotIn("R5-971-daemon-4.5s-rss_settled_bytes", ids)
        self.assertIn("R5-971-daemon-6s-rss_settled_bytes", ids)

    def test_bad_arm_cannot_enter_a_contrast(self):
        self.matrix()
        path = self.root / "cap8-retain"
        for part in ("warm", "r8"):
            file = path / part / "report.json"
            wrong = json.loads((self.root / "cap16-retain" / part / "report.json").read_text())
            file.write_text(json.dumps(wrong))
        self.seal()
        doc = ab_materialize.materialize(self.root)
        self.assertEqual(len(doc["cells"]), 99)
        self.assertFalse(any("cap8-retain" in d["id"] for d in doc["deltas"]))
        self.assertTrue(any("cap8-evict" in d["id"] for d in doc["deltas"]))

    def test_damaged_width_and_snapshot_stay_local(self):
        self.matrix()
        for name, value in (("post_close", None), ("turn_wall_ns", None), ("width", None)):
            path = self.root / "cap8-retain/r8/report.json"
            doc = json.loads(path.read_text())
            original = doc["runs"][0][name]
            doc["runs"][0][name] = value
            path.write_text(json.dumps(doc))
            rendered = self.render(ab=True)
            self.assertIn("unavailable", " ".join(rendered["cap8-retain", "R8 width 1"]))
            self.assertIn("12.000 ±", rendered["cap8-retain", "R8 width 8"][4])
            doc["runs"][0][name] = original
            path.write_text(json.dumps(doc))

    def test_live_hash_and_replay_size_are_bound(self):
        for row in ("r9", "r11"):
            self.write(f"{row}-971-n5/report.json", dict(IDENTITY, rows=[observation()],
                       daemon_sha256_before=HASH, daemon_sha256_after=HASH))
        self.replay(1000, 100, [1, 2])
        self.replay(50000, 200, [1, 2])
        path = self.root / "tui-971-1000/summary.json"
        doc = json.loads(path.read_text())
        doc["samples"][0]["tui_replay_rows"] = 50000
        path.write_text(json.dumps(doc))
        rendered = self.render()
        for row in ("R9", "R11"):
            self.assertIn("build hash mismatch", rendered[row, "971"][3])
        self.assertIn("replay build or size mismatch", rendered["R10", "971"][3])
        self.assertIn("50000 rows: 200.00", rendered["R10", "971"][3])

    def test_missing_round_and_repeated_round(self):
        for indices in ([0], [0, 0]):
            self.write("conformance-971-good/report.json", dict(
                original_sha256_after=HASHES["haider"], original_sha256_before=HASHES["haider"],
                hashes_unchanged=True, expected_rounds=2,
                rounds=[dict(round=i, large_reply=dict(status="PASS", evidence=dict(
                    cpu_total_ms=1, harness_wall_ms=1, peak_rss_bytes=16384))) for i in indices]))
            self.assertNotIn("R3-971-client-rss_peak_bytes", self.materialize())
            self.assertIn("unavailable", self.render()["R3", "971"][3])
