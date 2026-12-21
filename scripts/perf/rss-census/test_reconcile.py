"""Mutation pins for the census reconciliation contract (V1–V13)."""

import copy
import unittest

import reconcile


def cell():
    return {"id": "R1/971/rss_peak", "row": "R1", "metric": "rss_peak_bytes",
            "total_bytes": 30 * reconcile.MIB, "basis": "footprint_bridge",
            "components": [
                {"name": "physical_footprint", "bytes": 8 * reconcile.MIB},
                {"name": "rss_minus_footprint", "bytes": 22 * reconcile.MIB}],
            "residual_bytes": 0, "status": "RECONCILED", "non_additive": {},
            "n": 5, "range_bytes": 0, "peak_source": "sampled",
            "processes": 1, "binary_sha256": "a" * 64,
            "launch_mode": "exec_idle"}


class ReconcileVariants(unittest.TestCase):
    def setUp(self):
        self.entry = cell()

    def bad(self, edit):
        entry = copy.deepcopy(self.entry)
        edit(entry)
        with self.assertRaises(reconcile.ReconciliationError):
            reconcile.check_entry(entry)

    def test_v1_mib_is_binary_and_integer_bytes(self):
        self.assertEqual(reconcile.MIB * 30, 31_457_280)
        self.bad(lambda e: e.update(total_bytes=30.0))

    def test_v2_peak_authority_is_explicit(self):
        self.bad(lambda e: e.pop("peak_source"))
        self.entry["peak_source"] = "wait4_high_water"
        self.bad(lambda e: None)
        self.entry["peak_scope"] = "reaped_launch_tree_max_hwm"
        reconcile.check_entry(self.entry)
        self.bad(lambda e: e.update(peak_scope="CLI_only_without_self_measurement"))

    def test_v3_combined_requires_simultaneous_sample(self):
        self.bad(lambda e: e.update(processes=2, combined_method="sum_of_maxima"))

    def test_v3_process_contributions_require_pair_authority(self):
        self.entry.update(basis="two_process_sum", processes=2,
                          combined_method="simultaneous_sample", components=[
                              {"name": "tui_process", "bytes": 10 * reconcile.MIB},
                              {"name": "daemon_process", "bytes": 20 * reconcile.MIB}])
        reconcile.check_entry(self.entry)
        self.bad(lambda e: e.update(combined_method="sum_of_maxima"))
        self.bad(lambda e: e["components"].append({"name": "physical_footprint", "bytes": 0}))

    def test_v4_shared_page_counter_cannot_enter_footprint_sum(self):
        self.bad(lambda e: e["components"].append({"name": "image_text", "bytes": 0}))

    def test_v5_allocator_capacity_is_non_additive(self):
        self.bad(lambda e: e["non_additive"].update(physical_footprint=8 * reconcile.MIB))

    def test_v6_idle_timer_edge_is_named(self):
        self.bad(lambda e: e.update(row="R5"))
        self.entry.update(row="R5", sample_offset_s="4.5")
        reconcile.check_entry(self.entry)

    def test_v7_concurrency_requires_native_close_and_width(self):
        self.bad(lambda e: e.update(row="R8", width=4, close_mode="detach"))

    def test_v8_launch_mode_is_named(self):
        self.bad(lambda e: e.pop("launch_mode"))

    def test_v9_large_reply_exact_size(self):
        self.bad(lambda e: e.update(row="R3", reply_bytes=1_100_000))

    def test_v10_dropped_component_fails_arithmetic(self):
        self.bad(lambda e: e["components"].pop())

    def test_v11_unmeasured_parts_require_a_reason_and_no_residual(self):
        self.entry.pop("basis")
        self.entry.update(components=None, residual_bytes=None, status="UNRESOLVED", reason="no regions")
        reconcile.check_entry(self.entry)
        self.bad(lambda e: e.pop("reason"))
        self.bad(lambda e: e.update(residual_bytes=0))
        self.bad(lambda e: e.update(status="RECONCILED"))

    def test_v12_binary_identity_is_named(self):
        self.bad(lambda e: e.update(binary_sha256=""))

    def test_v13_count_and_spread_are_valid(self):
        self.bad(lambda e: e.update(n=0))
        self.bad(lambda e: e.update(range_bytes=-1))

    def test_large_residual_requires_unresolved_status(self):
        self.bad(lambda e: e.update(residual_bytes=2 * reconcile.MIB,
                                    total_bytes=32 * reconcile.MIB))
        self.entry.update(residual_bytes=2 * reconcile.MIB,
                          total_bytes=32 * reconcile.MIB, status="UNRESOLVED")
        reconcile.check_entry(self.entry)

    def test_delta_arithmetic_and_overlap(self):
        delta = {"id": "971-to-972/R3", "is_delta": True, "total_bytes": -1024,
                 "basis": "footprint_components", "endpoints": reconcile.endpoints(cell()) * 2,
                 "components": [{"name": "private_malloc", "bytes": -2048}],
                 "residual_bytes": 1024, "status": "RECONCILED"}
        reconcile.check_entry(delta, delta=True)
        delta["components"].append({"name": "private_malloc", "bytes": 0})
        with self.assertRaises(reconcile.ReconciliationError):
            reconcile.check_entry(delta, delta=True)

    def test_unused_malloc_zone_basis_is_rejected(self):
        self.entry.update(basis="malloc_zone_rss", components=[
            {"name": "zone_live_allocated", "bytes": 5 * reconcile.MIB},
            {"name": "zone_free_but_resident", "bytes": 20 * reconcile.MIB},
            {"name": "other_rss", "bytes": 5 * reconcile.MIB}])
        with self.assertRaisesRegex(reconcile.ReconciliationError, "invalid or overlapping"):
            reconcile.check_entry(self.entry)


class AccountingTests(unittest.TestCase):
    def test_6_disjoint_component_names_per_basis(self):
        for delta in (False, True):
            for basis, terms in [
                ("subsystem_delta", [("physical_footprint", 8), ("rss_minus_footprint", 22), ("image_text", 1)]),
                ("footprint_components", [("private_malloc", 15), ("zone_live_allocated", 15)]),
                ("footprint_components", [("tui_private_unattributed", 29), ("private_malloc", 1)]),
            ]:
                entry = dict(cell(), basis=basis, is_delta=delta, endpoints=reconcile.endpoints(cell()) * 2,
                             components=[dict(name=k, bytes=v * reconcile.MIB) for k, v in terms],
                             residual_bytes=(30 - sum(v for _, v in terms)) * reconcile.MIB)
                with self.subTest(delta=delta, terms=terms), self.assertRaises(reconcile.ReconciliationError):
                    reconcile.check_entry(entry, delta=delta)

    def test_arithmetic_with_unchanged_keys(self):
        entry = cell()
        entry["components"][0]["bytes"] += 1
        with self.assertRaisesRegex(reconcile.ReconciliationError, "residual !="):
            reconcile.check_entry(entry)

    def test_combined_counters_checked_even_off_peak(self):
        from materialize import paired_samples
        samples = [dict(rss_bytes=a, companion_rss_bytes=b, combined_rss_bytes=a+b,
                        footprint_bytes=1, companion_footprint_bytes=2, combined_footprint_bytes=3,
                        pair_read_span_ns=1) for a, b in [(1, 20), (10, 1)]]
        for i, sample in enumerate(samples):
            sample.update(program_before="/tui", program_after="/tui", companion_program_before="/daemon",
                          companion_program_after="/daemon", monotonic_ns=i*2_000_000_000)
        tui = dict(program="/tui", companion_program="/daemon", painted_monotonic_ns=0, samples=samples)
        samples[1]["combined_rss_bytes"] += 1
        with self.assertRaisesRegex(ValueError, "same-iteration"):
            paired_samples({"tui": tui}, "rss_bytes", True)


if __name__ == "__main__":
    unittest.main()
