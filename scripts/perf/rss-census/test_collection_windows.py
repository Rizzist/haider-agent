"""Faults at the boundary between the OS, collector and sealed report."""

import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch

import collect
import conformance_rounds as conf
import materialize
import measure
import measurements as m
import r8_driver
import run_seal as seal
import snapshot
import tui_live_short as live
import turnperf_support as support
from test_collection import jsonl
from test_measurements import burst, snap
from test_sealed_run import BUILDS, SHA, stream, width
from test_snapshot import FIELDS
from time_units import CPU_KEYS, time_record


class WindowTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for name in BUILDS:
            (self.root / name).write_text("fixture")

    def record(self, name, scenario, **kwargs):
        root = self.root / name
        path = root / "case/report.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        options = kwargs.pop("options", {})
        path.write_text(json.dumps(dict(schema=seal.SCHEMA[scenario], repeats=1,
            hashes_unchanged=True, sha256_before=SHA, sha256_after=SHA, **kwargs)))
        collection = seal.Collection(root)
        collection.record(path, scenario, "973", BUILDS, 1, **options)
        collection.finish()
        return m.Census(seal.Run(root), "973")

    def test_idle_deadlines_are_independent(self):
        profile, clock = MagicMock(), MagicMock()
        profile.status.return_value = (42, 1, {})
        now = [0]
        def advance(s):
            now[0] += round(s * 10**9)
        clock.monotonic_ns.side_effect = lambda: now[0]
        clock.monotonic.side_effect = lambda: now[0] / 1e9
        clock.sleep.side_effect = advance
        sampler = MagicMock()
        sampler.return_value.__enter__.return_value.samples = stream()
        for delay in (.1, 2.25, 6, 12):
            with self.subTest(delay=delay):
                now[0] = 0
                profile.ready.side_effect = lambda: advance(delay)
                out = self.root / str(delay)
                with patch.multiple(measure, time=clock, ThrowawayProfile=MagicMock(return_value=profile),
                                    Sampler=sampler, snapshot=lambda *args: snap(), slot_state=dict), \
                        patch.object(measure.tempfile, "mkdtemp", return_value=str(self.root)):
                    measure.idle(SimpleNamespace(binary_dir=self.root, output=out, helper=None,
                        expected_haiderd_sha256=None, contender="973", diagnostics=False, repeats=1))
                report = json.loads((out / "report.json").read_text())
                c = seal.Collection(out)
                c.record(out / "report.json", "r1", "973", report["binary_hashes_before"], 1)
                c.finish()
                result = materialize.materialize(out)
                for target in (2, 10):
                    point = report["runs"][0]["snapshots"][f"{target}s"]
                    key = f"R1-973-daemon-{target}s-rss_settled_bytes"
                    self.assertEqual(key in result["medians"], delay <= target + .25)
                    self.assertEqual(point["actual_offset_s"], max(target, delay))
                    if delay > target + .25:
                        self.assertIn("checkpoint", result["unavailable"][key])
                self.assertEqual(report["rss_settled_10s"] is None, delay > 10.25)

    def test_each_warm_offset_checks_both_edges(self):
        for label in m.OFFSETS:
            target = float(label)
            for delta in (-.001, 0, .249, .25, .250001, .6, 7):
                row = burst()
                row["snapshots"][label].update(capture_start_s=target, actual_offset_s=target+delta)
                with self.subTest(offset=target, delta=delta):
                    self.assertEqual(bool(m.Burst(m.Group([row]), {"sessions_per_burst": 60}).snapshots[label].reason),
                                     not 0 <= delta <= .25)

    def test_live_window_ends_before_both_snapshots(self):
        profile = SimpleNamespace(status=lambda: (42, 1, {}), haider="local")
        args = SimpleNamespace(helper=None, output=self.root, tui_binary=self.root / "haider-tui")
        now = [0]
        def tick(*args):
            now[0] += .5 if now[0] < 2 else step
            return [1], [], []
        def read(pid):
            return dict(pid=pid, start_ticks=1, time_fields={k: time_record("nanoseconds", "fixture")
                        for k in CPU_KEYS}, **dict.fromkeys(CPU_KEYS, 1))
        program = str(args.tui_binary.resolve())
        class Sampler:
            def __init__(self, *args):
                self.samples = [dict(stream()[0], monotonic_ns=500_000_000,
                                     program_before=program, program_after=program)]
            def __enter__(self):
                return self
            def __exit__(self, *args):
                self.samples.append(dict(self.samples[-1], monotonic_ns=int(now[0]*1e9),
                                         rss_bytes=(10 if now[0] > 4 else 1) << 20))
        def capture(*args):
            now[0] += 1
            return snap()
        fake_os = MagicMock()
        fake_os.read.return_value = b"\x1b[?1049h turnperf complete"
        fake_os.waitpid.return_value = (41, 0)
        fake_os.waitstatus_to_exitcode.return_value = 0
        clock = SimpleNamespace(monotonic=lambda: now[0], monotonic_ns=lambda: int(now[0]*1e9),
                                sleep=lambda s: None)
        with patch.multiple(live, os=fake_os, pty=SimpleNamespace(fork=lambda: (41, 1)), time=clock,
                            fcntl=MagicMock(), select=SimpleNamespace(select=tick), Sampler=Sampler,
                            snapshot=capture, reading=read):
            for step in (.5, 1):
                now[0] = 0
                data = live.pty_probe(profile, "s", args, 1)
                self.assertLessEqual(data["samples"][-1]["monotonic_ns"], data["checkpoint_monotonic_ns"])
                self.assertEqual(data["actual_offset_s"], 1.5 + step)
                self.assertEqual(data["sampled_peak_rss_bytes"], 1 << 20 if step == .5 else None)
                for key in ("settled", "daemon_settled"):
                    self.assertIn("checkpoint", data[key]["unavailable"])

    def test_replay_excludes_launcher_and_vmmap(self):
        budget = runpy.run_path(str(Path(measure.__file__).parent.parent / "client-footprint-budget.py"))
        probe = budget["measure_tui"]
        events = []
        class Sampler:
            def __init__(self, pid):
                self.samples, self.thread = stream(pid), MagicMock()
                self.thread.is_alive.return_value = False
            def __enter__(self):
                events.append("start")
            def __exit__(self, *args):
                events.append("stop")
        def frame(*args):
            events.append("paint")
            return b"\x1b[?1049h\x1b[36;1H"
        def path(pid, buffer, length):
            buffer.value = os.fsencode(self.root / "haider-tui")
            return 1
        metrics = MagicMock()
        metrics.read.side_effect = lambda pid: events.append("read") or {"time_fields": {}}
        metrics.lib.proc_pidpath.side_effect = path
        with patch.object(measure, "Sampler", Sampler), patch.dict(probe.__globals__,
                pty=SimpleNamespace(fork=lambda: (41, 1)), fcntl=MagicMock(),
                select=SimpleNamespace(select=lambda *a: ([1], [], [])),
                os=SimpleNamespace(kill=MagicMock(), close=MagicMock(), read=frame, fsdecode=os.fsdecode),
                require_load_below=lambda *a: 0, terminate_pty_child=MagicMock(),
                save_vmmap=lambda *a: events.append("diagnostic") or {}):
            sample = probe(haider=self.root / "haider", env={}, graphics=False, settle_seconds=0,
                  load_limit=1, load_wait_seconds=0, metrics=metrics, artefact_dir=self.root,
                  rss_census_sampler=True)
        self.assertEqual(events, ["paint", "start", "stop", "read", "diagnostic"])
        self.assertGreaterEqual(sample["actual_offset_s"], 0)

    def test_missing_process_and_combined_bounds(self):
        for client, daemon in ((0, 30), (20, 0), (0, 0), (20, 30), (30, 20)):
            for peak in (0, 1, 29, 30, 40, 50, 51):
                row = dict(client_peak_rss_kib=client, daemon_peak_rss_kib=daemon, peak=peak)
                accepted = client > 0 and daemon > 0 and max(client, daemon) <= peak <= client + daemon
                with self.subTest(row=row):
                    self.assertEqual(not m.Group([row]).map(lambda r: m.combined(r, "peak")).reason, accepted)
        row = burst()
        row["turns"][29].update(daemon_peak_rss_kib=0)
        self.record("lost", "warm", toggles={}, sessions_per_burst=60, rows=[row])
        result = materialize.materialize(self.root / "lost")
        for name in ("daemon", "combined"):
            self.assertIn("unobserved", result["unavailable"][f"R4-973-{name}-rss_peak_bytes"])
        self.assertIn("R4-973-client-rss_peak_bytes", result["medians"])

    def test_fallback_cpu_is_excluded_only_for_census(self):
        def run():
            return support.run_command([sys.executable, "-c", "import time; time.sleep(.04)"],
                    env=dict(os.environ), cwd=self.root, timeout=5, observe_pid=os.getpid())
        with patch.object(support, "_process_usage", return_value=None), \
                patch.object(support.subprocess, "run", return_value=SimpleNamespace(stdout="17")) as ps:
            with patch.dict(os.environ, HAIDER_RSS_CENSUS_NATIVE_ONLY="1"):
                result = run()
            ps.assert_not_called()
            self.assertFalse(result.combined_peak_rss_kib)
            with patch.dict(os.environ, HAIDER_RSS_CENSUS_NATIVE_ONLY="0"):
                self.assertEqual(run().observed_peak_rss_kib, 17)
            self.assertTrue(ps.called)

    def test_failed_case_does_not_remove_its_peers(self):
        names = [conf.LARGE, *sorted(conf.NO_TOOL)]
        for fault in ("failed", "missing", "duplicate"):
            for name in names:
                cases = [dict(name=k, status="PASS", evidence=dict(peak_rss_bytes=20000)) for k in names]
                item = cases[names.index(name)]
                if fault == "failed":
                    item.update(status="FAIL")
                elif fault == "missing":
                    cases.remove(item)
                else:
                    cases.append(item)
                path = self.root / "round.json"
                path.write_text(json.dumps(dict(cases=cases, overall="FAIL")))
                data = self.record(fault + name, "conformance", expected_rounds=1,
                    original_sha256_before=SHA, original_sha256_after=SHA, options=dict(failed=True),
                    rounds=[dict(conf.round_result(path), round=0, exit_code=1)])
                with self.subTest(fault=fault, name=name):
                    for k in names:
                        group = data.rounds.map(lambda r: m.case(r, k))
                        self.assertEqual(bool(group.reason), k == name)
                        if k != name:
                            self.assertEqual(group.items[0]["peak_rss_bytes"], 20000)

    def test_preflight_all_pins(self):
        for args in (["--include", "971", str(self.root)], ["--ab"]):
            with self.subTest(args=args), patch.object(collect.subprocess, "run") as launch, \
                    patch.object(sys, "argv", ["collect", "collect", "--output", str(self.root / args[0]),
                        "--only", "r8", "--helper", "fixture", "--binary-dir", str(self.root), *args]):
                with self.assertRaises(SystemExit):
                    collect.main()
                launch.assert_not_called()

    def test_cut_or_impossible_mapping(self):
        header = "# pid=1 capture_wall_ns=1 rss_bytes=16 footprint_bytes=8 user_cpu_ns=1 system_cpu_ns=1"
        a = "0x1000\t16\t16\t8\t8\t0\t5\t5\t0\t1\t0\t"
        b = a.replace("1000", "1010")
        for tail in ([a], [a, b], [a, a, "# end 2"], [a, b.replace("1010", "100f"), "# end 2"],
                     [a.replace("16", "0", 1), "# end 1"], [a.replace("16", "15", 1), "# end 1"],
                     [a, "# end 2"], [a, b, "# end 2"]):
            with self.subTest(rows=tail):
                text = "\n".join([header, FIELDS, *tail])
                if tail == [a, b, "# end 2"]:
                    self.assertEqual(snapshot.parse_regions(text, self.root)["region_count"], 2)
                else:
                    with self.assertRaises(ValueError):
                        snapshot.parse_regions(text, self.root)

    def test_subject_and_window_across_series(self):
        for i, edit in enumerate(({}, {"pid": 99}, {"start_ticks": 77}, {"start_ticks": None},
                                  {"monotonic_ns": 10**10}, {"pid": 42, "start_ticks": 1})):
            samples = [dict(s, start_ticks=1, rss_bytes=16384) for s in stream()]
            endpoints = [dict(s) for s in samples]
            samples[-1].update(edit)
            if i == 5:
                for s in endpoints:
                    s["pid"] = 99
            row = dict(width(2), pid=42, samples=samples, readings=endpoints)
            d = self.record(str(i), "r8", runs=[row, width(4)], options=dict(widths=[2, 4]))
            with self.subTest(edit=edit):
                self.assertEqual(bool(d.widths[2].map(m.checked_peak).reason), i != 0)
                self.assertEqual(d.widths[4].map(m.checked_peak).items, [16384])
            folder = self.root / f"replay{i}" / "case/run-1"
            folder.mkdir(parents=True)
            (folder / seal.STREAM).write_text(json.dumps(samples))
            replay = dict(run=1, pid=42, start_ticks=1, tui_sha256=SHA, tui_replay_rows=1000)
            d = self.record(f"replay{i}", "tui", samples=[replay], runs=1, options=dict(size=1000))
            with self.subTest(replay=edit):
                self.assertEqual(bool(d.streams[1000].reason), i in (1, 2, 3))

    def test_generation_matches_acceptance(self):
        for generation in (1, 3):
            client = MagicMock()
            client.call.return_value = dict(session_id="s", run_id="r", worker_generation=3)
            client.event.side_effect = [dict(session_id="s", envelope=dict(session_id="s", run_id="r",
                worker_generation=generation, payload=dict(type=k, state=v)))
                for k, v in (("run_state", "done"), ("session_state", "idle"))]
            accepted, event = map(json.loads, jsonl("s", "r").splitlines())
            text = "\n".join(map(json.dumps, [dict(accepted, worker_generation=3),
                                             dict(event, worker_generation=generation)]))
            for call in (lambda: r8_driver.turn(client, "s", 3, 0), lambda: seal.completed_turn(text, "single")):
                with self.subTest(generation=generation):
                    if generation == 3:
                        self.assertTrue(call())
                    else:
                        with self.assertRaises(RuntimeError):
                            call()

    def test_warm_and_live_subjects(self):
        for fault in ("turn", "snapshot", "companion"):
            row = dict(burst(), pid=42, start_ticks=1)
            for item in row["turns"]:
                item.update(daemon_pid=42)
            for item in row["snapshots"].values():
                item["rusage_v6"].update(start_ticks=1)
            row["turns"][29]["daemon_pid"] = 99 if fault == "turn" else 42
            row["snapshots"]["5"]["rusage_v6"]["start_ticks"] = 2 if fault == "snapshot" else 1
            warm = self.record(fault, "warm", toggles={}, sessions_per_burst=60, rows=[row]).warm
            with self.subTest(fault=fault):
                self.assertEqual(bool(warm.turns.reason), fault == "turn")
                self.assertEqual(bool(warm.snapshots["5"].reason), fault != "companion")
                self.assertEqual(bool(warm.snapshots["6"].reason), fault == "turn")
        for i, change in enumerate(({}, {"companion_start_ticks": 2}, {"companion_pid": 99})):
            samples = [dict(s, start_ticks=1, companion_pid=43, companion_start_ticks=1) for s in stream()]
            samples[-1].update(change)
            row = dict(repeat=1, session_id="s", daemon_pid=43,
                       turn=dict(index=0, run_id="r", session_id="s", exit_code=0),
                       tui=dict(pid=42, companion_pid=43, samples=samples))
            data = self.record("live"+str(i), "r11", rows=[row], daemon_sha256_before=SHA, daemon_sha256_after=SHA)
            with self.subTest(change=change):
                self.assertEqual(bool(data.live["R11"].reason), bool(change))

    def test_only_complete_captures_can_win(self):
        from m1_regions import peak_region_summary
        root = self.root
        (root / "daemon-regions.tsv").touch()
        header = "# pid=1 capture_wall_ns=1 rss_bytes=16 footprint_bytes=8 user_cpu_ns=1 system_cpu_ns=1"
        a = "0x1000\t16\t16\t8\t8\t0\t5\t5\t0\t1\t0\t"
        text = "\n".join([header, FIELDS, a, "# end 1"])
        (root / "daemon-regions-1-16.tsv").write_text(text)
        for rss in (32, 2**80):
            bad = text.replace("rss_bytes=16", f"rss_bytes={rss}")
            (root / "daemon-regions-2-32.tsv").write_text(bad if rss > 32 else bad.split("# end")[0])
            self.assertEqual(peak_region_summary(root, 1, 0, 32)["region_snapshot_capture_rss_bytes"], 16)

    def test_paired_settle_needs_a_recent_sample(self):
        for lag in (5_000_000, 250_000_000, 250_000_001, 2_000_000_000):
            sample = dict(monotonic_ns=2_000_000_000-lag, rss_bytes=16, companion_rss_bytes=8,
                          combined_rss_bytes=24, program_before="/tui", program_after="/tui",
                          companion_program_before="/daemon", companion_program_after="/daemon")
            run = {"tui": dict(painted_monotonic_ns=0, program="/tui", companion_program="/daemon",
                               samples=[dict(sample, monotonic_ns=0), sample])}
            for peak in (True, False):
                group = m.Group([run]).map(lambda r: materialize.paired_samples(r, "rss_bytes", peak))
                with self.subTest(lag=lag, peak=peak):
                    self.assertEqual(bool(group.reason), lag > 250_000_000)

    def test_modern_turn_requires_its_endpoints(self):
        row = dict(width(2), turn_cpu_ns=42)
        data = self.record("no-clock", "r8", runs=[row], options=dict(widths=[2]))
        self.assertIn("endpoint", data.widths[2].map(m.width_wall).reason)

    def test_real_cli_success_kind_and_done_state(self):
        accepted = dict(event="accepted", session_id="s", head_seq=1)
        for kind in ("success", "failure", "cancellation", "timeout"):
            event = dict(seq=1, session_id="s", run_id="r", worker_generation=1,
                         payload=dict(type="run_state", state="done", terminal_kind=kind))
            stdout = "\n".join(map(json.dumps, [accepted, event]))
            data = self.record(kind, "r2", samples=[dict(index=1, terminal_kind=kind)],
                parameters=dict(measured=1), mode="one-shot", failures=[],
                binaries={key: dict(sha256=SHA) for key in BUILDS})
            with self.subTest(kind=kind, source="one-shot"):
                self.assertEqual(bool(data.small.reason), kind != "success")
            with self.subTest(kind=kind, source="cli"):
                if kind == "success":
                    self.assertEqual(seal.completed_turn(stdout, "single")["run_id"], "r")
                else:
                    with self.assertRaises(RuntimeError):
                        seal.completed_turn(stdout, "single")
