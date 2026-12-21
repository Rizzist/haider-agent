"""Recollect the same measurements in different orders, before sealing."""
import copy
from fractions import Fraction
import json
from pathlib import Path
import random
import tempfile
import unittest

import ab_report
import attribution_table
from measurements import ARMS
import report_table
from run_seal import LAYOUT, STREAM
from test_sealed_run import SealedReports, stream
from time_units import median_mad

MIB = 1 << 20
PAIRS = [(16 * MIB, 4 * MIB), (32 * MIB, 20 * MIB)]


def populate(row, rss, fp, directory):
    def observe(sample):
        sample.update(rss_bytes=rss, footprint_bytes=fp)
        if "companion_rss_bytes" in sample:
            sample.update(companion_rss_bytes=rss, companion_footprint_bytes=fp,
                          combined_rss_bytes=2*rss, combined_footprint_bytes=2*fp)

    def settle(snap):
        observe(snap["rusage_v6"])
        snap["private_components_bytes"] = dict(malloc=fp, stacks=0)

    if "tui_replay_rows" in row:
        row.update(resident_bytes=rss, phys_footprint_bytes=fp)
        samples = stream()
        for sample in samples:
            observe(sample)
        path = directory / f"run-{row['run']}" / STREAM
        path.parent.mkdir(exist_ok=True)
        path.write_text(json.dumps(samples))
    data = row.get("tui", row)
    for sample in data.get("samples", []):
        observe(sample)
    for snap in data.get("snapshots", {}).values():
        settle(snap)
    for key in ("post_turn", "post_close", "settled", "daemon_settled"):
        if key in data:
            settle(data[key])
    if "width" in data:
        data["peak_rss_bytes"] = rss


def entries(reports, ab=False):
    lines = reports[ab, attribution_table].splitlines()
    return {name: fields for name, *fields in
            (line.strip("|").strip().split(" | ") for line in lines
             if line.startswith("| ") and not line.startswith("| ID "))}


class AttributionTests(SealedReports, unittest.TestCase):
    def reports(self, pairs=PAIRS, *, arms=None, change=None, check_json=False):
        def prepare(doc, scenario, arm, size, directory):
            values = arms if arm in ARMS and arms else pairs
            key, index, first, count = LAYOUT[scenario]
            (doc["parameters"] if scenario == "r2" else doc)[count] = len(values)
            source, doc[key] = doc[key], []
            for template in source:
                reverse = (arm in ("972", "cap16-retain")) ^ (template.get("width") == 4 or size == 50000)
                for i, (rss, fp) in enumerate(reversed(values) if reverse else values):
                    row = dict(copy.deepcopy(template), **{index: first + i})
                    populate(row, rss, fp, directory)
                    if change:
                        change(row, i)
                    doc[key].append(row)
            return len(values)

        with tempfile.TemporaryDirectory() as root:
            self.root = Path(root)
            self.collect(prepare=prepare)
            reports = self.render(instrumentation=True)
            for path in self.root.glob("*.json"):
                if check_json and path.stem in ("True", "False"):
                    json.loads(path.read_text(), parse_float=lambda v: self.fail(f"float {v}"))
            return reports

    def test_generated_permutations_and_printed_sums(self):
        rng = random.Random(973)
        for n in (2, 3, 5, 6):
            pairs = [(rng.randrange(16*MIB, 40*MIB), rng.randrange(1, 15*MIB)) for _ in range(n)]
            runs = self.reports(pairs)
            self.assertEqual(runs, self.reports(pairs[::-1]))
            rng.shuffle(pairs)
            self.assertEqual(runs, self.reports(pairs))
            for ab in (False, True):
                self.assertIn("mean of n", runs[ab, attribution_table])
                for name, (total, counts, spread, parts, residual, status) in entries(runs, ab).items():
                    delta = "-to-" in name or name.startswith("instrumentation")
                    if delta:
                        self.assertEqual(Fraction(total), 0, name)
                    if "unavailable" in parts:
                        self.assertEqual(residual, "unavailable")
                        continue
                    terms = [Fraction(p.split()[-1]) for p in parts.split(", ")] + [Fraction(residual)]
                    self.assertEqual(sum(terms), Fraction(total), name)
                    if delta:
                        self.assertFalse(any(terms), name)

    def test_pairs_at_every_family_and_two_process_sums(self):
        reports = self.reports(PAIRS * 3)
        for ab, expected in ((False, 237), (True, 132)):
            rows = entries(reports, ab)
            absolute = {k:v for k,v in rows.items() if "-to-" not in k and not k.startswith("instrumentation")}
            self.assertEqual(len(absolute), expected)
            for name, fields in absolute.items():
                with self.subTest(name=name):
                    if name.startswith(("R2-", "R3-")) or name.startswith("R4-") and "peak" in name:
                        continue
                    fp = name.endswith("-footprint_bytes")
                    if "tui-daemon-combined" in name:
                        value = 12 if fp else 24
                        self.assertEqual(fields[0], f"+{2*value}.000")
                        for proc in ("daemon", "tui"):
                            self.assertIn(f"{proc}_process +{value}.000", fields[-3])
                    elif fp:
                        if name.startswith("R10-"):
                            self.assertIn("unavailable", fields[-3])
                            continue
                        self.assertIn("private_malloc +12.000", fields[-3])
                        self.assertIn("private_stacks +0.000", fields[-3])
                    else:
                        part = "rss_minus_footprint" if "peak" in name or name.startswith("R10-") else "shared_file_envelope"
                        self.assertIn(part + " +12.000", fields[-3])
                    self.assertEqual(fields[-2], "+0.000")

    def test_tied_totals(self):
        pairs = [(32*MIB, f*MIB) for f in (4, 20, 12, 12, 12)]
        rows = entries(self.reports(pairs))
        self.assertIn("shared_file_envelope +20.000", rows["R8-973-daemon-w4-post-close-rss_settled_bytes"][-3])
        self.assertIn("shared_file_envelope +0.000", rows["R8-973-post-close-marginal-2-to-4"][-3])

    def test_unknown_is_not_measured_zero(self):
        reports = self.reports()
        for ab, count in ((False, 38), (True, 8)):
            unknowns = [f for k, f in entries(reports, ab).items()
                        if k.startswith(("R2-", "R3-")) or "R4-" in k and k.endswith("rss_peak_bytes")]
            self.assertEqual(len(unknowns), count)
            for fields in unknowns:
                self.assertIn("unavailable", fields[-3])
                self.assertEqual(fields[-2], "unavailable")
                self.assertNotIn("+0.000", fields[-3])

    def test_negative_gap_and_missing_parts_keep_totals(self):
        def damage(row, i):
            if "width" in row and i:
                del row["samples"][0]["footprint_bytes"]
                del row["post_turn"]["private_components_bytes"]["stacks"]
                row["post_close"]["rusage_v6"]["footprint_bytes"] = 33*MIB
        reports = self.reports(change=damage)
        for ab in (False, True):
            rows = entries(reports, ab)
            arm = "cap16-retain" if ab else "973"
            for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes", "post-close-rss_settled_bytes"):
                fields = rows[f"R8-{arm}-daemon-w2-{suffix}"]
                self.assertEqual(fields[0], "+24.000")
                self.assertIn("unavailable", fields[-3])
                self.assertEqual(fields[-2], "unavailable")
                self.assertEqual(fields[-1], "UNRESOLVED")
                if "post-close" in suffix:
                    self.assertIn("RSS below footprint", fields[-3])
            for key, fields in rows.items():
                if "marginal-" in key:
                    self.assertIn("unavailable", fields[-3], key)

    def test_missing_pair_or_replay_part_is_local(self):
        def damage(row, i):
            if "tui" in row and i:
                for sample in row["tui"]["samples"]:
                    sample["companion_rss_bytes"] = None
            if "tui_replay_rows" in row and i:
                del row["phys_footprint_bytes"]
        rows = entries(self.reports(change=damage))
        for name, total in (("R9-973-tui-daemon-combined-rss_peak_bytes", "+48.000"),
                            ("R11-973-tui-daemon-combined-rss_settled_bytes", "+48.000"),
                            ("R10-973-tui-50000-rows-rss_settled_bytes", "+24.000"),
                            ("R10-973-1000-to-50000-rss", "+0.000")):
            self.assertEqual(rows[name][0], total)
            self.assertIn("unavailable", rows[name][-3])
        self.assertIn("rss_minus_footprint +12.000", rows["R9-973-tui-paired-rss_peak_bytes"][-3])

    def test_peak_uses_footprint_at_the_rss_maximum(self):
        def add_sample(row, i):
            if "width" in row:
                row["samples"].insert(0, dict(pid=42, start_ticks=1, rss_bytes=15*MIB, footprint_bytes=14*MIB))
        rows = entries(self.reports(change=add_sample))
        self.assertIn("physical_footprint +12.000", rows["R8-973-daemon-w2-rss_peak_bytes"][-3])

    def test_positive_gap_never_drops_six_cells(self):
        reports = self.reports([(32*MIB, 28*MIB), (16*MIB, 12*MIB)]*3)
        for ab in (False, True):
            rows = entries(reports, ab)
            arm = "cap8-retain" if ab else "973"
            for w in (1, 8):
                for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes", "post-close-rss_settled_bytes"):
                    name = f"R8-{arm}-daemon-w{w}-{suffix}"
                    self.assertIn(name, rows)
                    self.assertIn(" +4.000", rows[name][-3])

    def test_opposite_residuals_never_reconcile(self):
        def cancel(row, i):
            if "post_close" in row:
                row["post_close"]["private_components_bytes"]["malloc"] += (-1)**i * 3*MIB
        rows = entries(self.reports(change=cancel))
        for name in ("R8-973-daemon-w2-post-close-rss_settled_bytes", "R8-973-post-close-marginal-2-to-4"):
            self.assertEqual(rows[name][-1], "UNRESOLVED")
            self.assertEqual(rows[name][-2], "+0.000")

    def test_both_endpoint_counts_and_ranges(self):
        reports = self.reports(PAIRS*2 + PAIRS[:1], arms=PAIRS*3)
        rows = entries(reports, True)
        inst = [f for k, f in rows.items() if k.startswith("instrumentation")]
        self.assertEqual(len(inst), 33)
        for fields in inst:
            self.assertEqual(fields[1], "5 / 6")
        self.assertEqual(rows["AB-cap16-retain-to-cap8-retain-marginal-2-to-4-rss_peak_bytes"][1],
                         "6 / 6 / 6 / 6")
        self.assertEqual(rows["instrumentation-R8-cap16-retain-daemon-w2-rss_peak_bytes"][:3],
                         ["+1.600", "5 / 6", "16.000 / 16.000"])
        self.assertIn("22.40", reports[False, attribution_table])
        self.assertIn("16.00 ± 0.00", reports[False, report_table])

    def test_integer_byte_rounding(self):
        def near(row, i):
            if "width" in row:
                rss = {1:25192038, 2:25166348, 4:25167397, 8:25165824}[row["width"]]
                populate(row, rss + (i if row["width"] <= 2 else 0), 12*MIB, None)
        reports = self.reports(change=near)
        self.assertIn("w1: 24.03 ±", reports[False, report_table])
        self.assertIn("R8 width 2 | 24.001 ±", reports[True, ab_report])
        self.assertEqual(entries(reports)["R8-973-marginal-2-to-4"][0], "+0.000")

    def test_outputs_are_float_free(self):
        self.reports(PAIRS + PAIRS[:1], check_json=True)

    def test_exact_diagnostics(self):
        stats = median_mad([0, 25192039])
        for key in ("median", "mad"):
            self.assertEqual(Fraction(stats[key]), Fraction(25192039, 2))
        json.dumps(stats)
