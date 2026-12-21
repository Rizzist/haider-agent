"""Product CPU units and incomplete CLI cohorts must remain explicit."""

import unittest

from tui_live_short import workload_timing


class TuiTimingTests(unittest.TestCase):
    def test_product_components_and_nanosecond_wall_boundary(self):
        result = workload_timing(
            [{"client_tree_cpu_ms": 20.5}, {"client_tree_cpu_ms": 10.25}],
            {"checkpoint_cpu": {"tui_tree_cpu_ns": 17_000_000,
                                "daemon_lifetime_tree_cpu_ns": 42_500_000},
             "checkpoint_monotonic_ns": 4_000_000_000},
            2_000_000_000)
        self.assertEqual(result["product_cpu_ns"], 90_250_000)
        self.assertEqual(result["wall_ns"], 2_000_000_000)

    def test_missing_turn_cpu_cannot_become_zero(self):
        with self.assertRaises(KeyError):
            workload_timing([{}], {"checkpoint_cpu": {"tui_tree_cpu_ns": 1, "daemon_lifetime_tree_cpu_ns": 2}}, 0)


if __name__ == "__main__":
    unittest.main()
