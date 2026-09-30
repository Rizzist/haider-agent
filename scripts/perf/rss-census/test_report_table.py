"""CPU-unit and replay-window regression controls for reused raw evidence."""

import json
from pathlib import Path
import tempfile
import unittest

from report_table import replay_wall_ms, snapshot_cpu_ms


class ReportTimingTests(unittest.TestCase):
    def test_old_ticks_and_corrected_ns_have_same_cpu(self):
        old = {"rusage_v6": {"user_cpu_ns": 3000, "system_cpu_ns": 6000}}
        corrected = {"rusage_v6": {"user_cpu_ns": 125000, "system_cpu_ns": 250000}}
        self.assertEqual(snapshot_cpu_ms(old, 125 / 3), snapshot_cpu_ms(corrected, 1))
        self.assertEqual(snapshot_cpu_ms(corrected, 1), .375)

    def test_replay_wall_uses_sampling_interval(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "samples.json"
            path.write_text(json.dumps([{"monotonic_ns": 1000000}, {"monotonic_ns": 6500000}]))
            self.assertEqual(replay_wall_ms({"samples": [{"rss_census_samples_path": str(path)}]}), [5.5])


if __name__ == "__main__":
    unittest.main()
