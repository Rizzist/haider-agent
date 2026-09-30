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
            "n": 5, "spread_bytes": 0, "peak_source": "sampled",
            "processes": 1, "binary_sha256": "a" * 64,
            "instrumentation_overhead_bytes": None, "launch_mode": "exec_idle"}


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
        self.entry.update(row="R5", sample_offset_s=4.5)
        reconcile.check_entry(self.entry)

    def test_v7_concurrency_requires_native_close_and_width(self):
        self.bad(lambda e: e.update(row="R8", width=4, close_mode="detach"))

    def test_v8_launch_mode_is_named(self):
        self.bad(lambda e: e.pop("launch_mode"))

    def test_v9_large_reply_exact_size(self):
        self.bad(lambda e: e.update(row="R3", reply_bytes=1_100_000))

    def test_v10_dropped_component_fails_arithmetic(self):
        self.bad(lambda e: e["components"].pop())

    def test_v11_instrumentation_overhead_is_named(self):
        self.bad(lambda e: e.pop("instrumentation_overhead_bytes"))

    def test_v12_binary_identity_is_named(self):
        self.bad(lambda e: e.update(binary_sha256=""))

    def test_v13_count_and_spread_are_valid(self):
        self.bad(lambda e: e.update(n=0))
        self.bad(lambda e: e.update(spread_bytes=-1))

    def test_large_residual_requires_unresolved_plan(self):
        self.bad(lambda e: e.update(residual_bytes=2 * reconcile.MIB,
                                    total_bytes=32 * reconcile.MIB))
        self.entry.update(residual_bytes=2 * reconcile.MIB,
                          total_bytes=32 * reconcile.MIB, status="UNRESOLVED",
                          reason="unclassified private pages",
                          next_measurement="heap stack logging")
        reconcile.check_entry(self.entry)

    def test_delta_arithmetic_and_overlap(self):
        delta = {"id": "971-to-972/R3", "is_delta": True, "total_bytes": -1024,
                 "basis": "subsystem_delta", "components": [{"name": "heap", "bytes": -2048}],
                 "residual_bytes": 1024, "status": "RECONCILED"}
        reconcile.check_entry(delta, delta=True)
        delta["components"].append({"name": "heap", "bytes": 0})
        with self.assertRaises(reconcile.ReconciliationError):
            reconcile.check_entry(delta, delta=True)

    def test_malloc_zone_split_rejects_resident_double_count(self):
        self.entry.update(basis="malloc_zone_rss", components=[
            {"name": "zone_live_allocated", "bytes": 5 * reconcile.MIB},
            {"name": "zone_free_but_resident", "bytes": 20 * reconcile.MIB},
            {"name": "other_rss", "bytes": 5 * reconcile.MIB}])
        reconcile.check_entry(self.entry)
        self.entry["components"].append({"name": "physical_footprint", "bytes": 0})
        with self.assertRaisesRegex(reconcile.ReconciliationError, "disjoint live/free/other"):
            reconcile.check_entry(self.entry)


if __name__ == "__main__":
    unittest.main()
