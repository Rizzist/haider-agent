"""One PID can run the launcher, CLI and TUI in succession."""

import itertools
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import measure
from materialize import materialize
from run_seal import Collection, SCHEMA
from test_live_tui_report import complete
from test_measurements import burst, snap
from test_sealed_run import BUILDS, SHA
from time_units import time_record

CLI, TUI, DAEMON = ("/bin/" + name for name in ("haider", "haider-tui", "haiderd"))
START = 1_000_000_000
END = START + 2_000_000_000
LIMIT = 250_000_000


def poll(when, before, after, rss, daemon=30):
    return dict(pid=42, start_ticks=1, companion_pid=43, companion_start_ticks=2,
                program_before=before, program_after=after,
                companion_program_before=DAEMON, companion_program_after=DAEMON,
                monotonic_ns=when, pair_read_span_ns=0,
                time_fields={k: time_record("nanoseconds", "fixture")
                             for k in ("monotonic_ns", "cpu_mach_ticks")},
                cpu_mach_ticks=when, rss_bytes=rss, footprint_bytes=rss//2,
                companion_rss_bytes=daemon, companion_footprint_bytes=10,
                combined_rss_bytes=rss+daemon, combined_footprint_bytes=rss//2+10,
                rss_kib=rss, companion_rss_kib=daemon)


def turn(samples):
    return dict(program=CLI, companion_program=DAEMON, pid=42, daemon_pid=43,
                started_monotonic_ns=START, ended_monotonic_ns=END, samples=samples,
                client_peak_rss_kib=90, daemon_peak_rss_kib=30, combined_simultaneous_peak_rss_kib=120)


class ProgramWindows(unittest.TestCase):
    def report(self, scenario, samples, paired=False, legacy=False):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "report.json"
            if scenario == "warm":
                row = burst()
                row["pid"] = 43
                for item in row["turns"]:
                    item.update(turn([poll(START, CLI, CLI, 10), poll(END, CLI, CLI, 12)]))
                row["turns"][29].update(turn(samples))
                if legacy:
                    for item in row["turns"]:
                        del item["samples"], item["program"]
                extra = dict(toggles={}, sessions_per_burst=60)
            else:
                tui = dict(program=TUI, companion_program=DAEMON, pid=42, companion_pid=43,
                           start_ticks=1, companion_start_ticks=2, samples=samples,
                           painted_monotonic_ns=START, checkpoint_monotonic_ns=END,
                           settled=snap(), daemon_settled=snap())
                if legacy:
                    del tui["program"], tui["companion_program"]
                    for s in samples:
                        for prefix in ("", "companion_"):
                            del s[prefix + "program_before"], s[prefix + "program_after"]
                row = dict(tui=tui, daemon_pid=43)
                complete(row, scenario, 1)
                row["workload_timing"] = dict(wall_ms=2400)
                extra = dict(daemon_sha256_before=SHA, daemon_sha256_after=SHA)
            source.write_text(json.dumps(dict(schema=SCHEMA[scenario], repeats=1, rows=[row],
                hashes_unchanged=True, sha256_before=SHA, sha256_after=SHA, **extra)))
            collection = Collection(root, historical=legacy)
            self.assertTrue(collection.record(source, scenario, "973", BUILDS, 1, paired=paired))
            collection.finish()
            return materialize(root)

    def test_each_counter_read_is_bracketed(self):
        for prefix in ("", "companion_"):
            order = []
            def lookup(pid):
                order.append(("path", pid))
                return CLI if len(order) == 1 else TUI
            def usage(pid):
                order.append(("usage", pid))
                return 42
            sample = {}
            with patch.object(measure, "program_path", lookup):
                self.assertEqual(measure.program_read(10, usage, sample, prefix), 42)
            self.assertEqual(order, [("path", 10), ("usage", 10), ("path", 10)])
            self.assertEqual(sample[prefix + "program_before"], CLI)
            self.assertEqual(sample[prefix + "program_after"], TUI)

    def test_program_and_endpoint_matrix(self):
        for scenario, paired in itertools.product(("r9", "r11", "warm"), (False, True)):
            if scenario == "warm" and paired:
                continue
            warm = scenario == "warm"
            program = CLI if warm else TUI
            wrapper = "/usr/bin/sandbox-exec" if warm else CLI
            prefix = ("R4" if warm else scenario.upper()) + "-973-"
            role = "client" if warm else "tui-paired" if paired else "tui-live" if scenario == "r9" else "tui-image"
            keys = [prefix + role + "-rss_peak_bytes"]
            if paired or warm:
                keys.append(prefix + ("combined" if warm else "tui-daemon-combined") + "-rss_peak_bytes")
            for label, first, last, valid in (
                    ("only launcher", None, None, False), ("old archive", None, None, False),
                    ("late", START+LIMIT+1, END, False), ("missed end", START, END-LIMIT-1, False),
                    ("inclusive", START+LIMIT, END-LIMIT, True), ("handover", START, END, True)):
                samples = [poll(START, wrapper, wrapper, 90)]
                if first is not None:
                    samples.extend([poll(first, program, program, 20), poll(last, program, program, 14)])
                samples.append(poll(END, program, wrapper, 70))
                with self.subTest(scenario=scenario, paired=paired, case=label):
                    doc = self.report(scenario, samples, paired, label == "old archive")
                    for key, value in zip(keys, (20, 50)):
                        if valid:
                            self.assertEqual(doc["medians"].get(key, {}).get("median_bytes"),
                                             value * (1024 if warm else 1))
                        else:
                            self.assertNotIn(key, doc["medians"])
                            self.assertIn("program not verified" if first is None else "window",
                                          doc["unavailable"][key])
                    timing = doc["timing"]["973"][prefix.split("-")[0]]
                    if warm:
                        self.assertIn(prefix+"daemon-rss_peak_bytes", doc["medians"])
                        self.assertIn("3000.00", timing[1])
                    else:
                        self.assertIn(prefix+role+"-rss_settled_bytes", doc["medians"])
                        if paired:
                            self.assertIn("2400.00", timing[1])
                            for metric in ("rss_settled_bytes", "footprint_bytes"):
                                self.assertEqual(prefix+"tui-daemon-combined-"+metric in doc["medians"], valid)
                            self.assertEqual(prefix+"daemon-tui-attached-rss_peak_bytes" in doc["medians"], valid)
                        elif valid:
                            self.assertIn("2750.00" if label == "inclusive" else "3000.00", timing[0])
                            self.assertIn("1500.00" if label == "inclusive" else "2000.00", timing[1])
                        else:
                            self.assertTrue(all("unavailable" in s for s in timing))

    def test_replacements_cannot_win_or_supply_a_split(self):
        for scenario in ("warm", "r9", "r11"):
            target = CLI if scenario == "warm" else TUI
            for before, after in itertools.product((target, "/other/"+target.split("/")[-1], None), repeat=2):
                with self.subTest(scenario=scenario, before=before, after=after):
                    samples = [poll(START, target, target, 20), poll(START+10, before, after, 90),
                               poll(END, target, target, 14)]
                    doc = self.report(scenario, samples, scenario != "warm")
                    winner = 90 if before == after == target else 20
                    totals = {c["id"]: c for c in doc["cells"]}
                    if scenario == "warm":
                        for name, value in (("client", winner), ("combined", winner+30)):
                            self.assertEqual(totals[f"R4-973-{name}-rss_peak_bytes"]["total_bytes"], value*1024)
                    else:
                        for name, value, part in (("tui-paired", winner, ("physical_footprint", winner//2)),
                                ("tui-daemon-combined", winner+30, ("tui_process", winner))):
                            cell = totals[f"{scenario.upper()}-973-{name}-rss_peak_bytes"]
                            self.assertEqual(cell["total_bytes"], value)
                            self.assertIn(dict(name=part[0], bytes=part[1]), cell["components"])

    def test_prepaint_sample_cannot_win_even_after_exec(self):
        samples = [poll(START-1, TUI, TUI, 90), poll(START, TUI, TUI, 20), poll(END, TUI, TUI, 15)]
        doc = self.report("r9", samples, paired=True)
        self.assertEqual(doc["medians"]["R9-973-tui-daemon-combined-rss_peak_bytes"]["median_bytes"], 50)

    def test_missing_native_read_only_removes_dependent_peaks(self):
        for key, name, peer in (("rss_kib", "client", "daemon"), ("companion_rss_kib", "daemon", "client")):
            samples = [poll(t, CLI, CLI, 20) for t in (START, END)]
            del samples[-1][key]
            doc = self.report("warm", samples)
            for absent in (name, "combined"):
                self.assertIn(f"R4-973-{absent}-rss_peak_bytes", doc["unavailable"])
            self.assertIn(f"R4-973-{peer}-rss_peak_bytes", doc["medians"])

    def test_unverified_companion_leaves_tui_peak(self):
        samples = [poll(t, TUI, TUI, 20) for t in (START, END)]
        for fault in (dict(companion_program_after=CLI), dict(companion_missing=True)):
            rows = [samples[0], dict(samples[-1], **fault)]
            doc = self.report("r11", rows, paired=True)
            self.assertIn("R11-973-tui-paired-rss_peak_bytes", doc["medians"])
            self.assertIn("R11-973-tui-daemon-combined-rss_peak_bytes", doc["unavailable"])
