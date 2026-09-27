"""The vmmap malloc-zone table is rounded and must keep live/free disjoint."""

import unittest

from vmmap_zone import quantity, zone


class VmmapZoneTests(unittest.TestCase):
    def test_binary_units_and_live_resident_split(self):
        self.assertEqual(quantity("24.0M"), 24 * 1048576)
        result = zone("DefaultMallocZone_0x123 48.8M 24.0M 24.0M 0K 21723 5318K 18.9M 79% 16")
        self.assertEqual(result["resident_bytes"], 24 * 1048576)
        self.assertEqual(result["live_allocated_bytes"], 5318 * 1024)
        self.assertGreater(result["resident_bytes"] - result["live_allocated_bytes"], 18 * 1048576)

    def test_missing_or_multiple_zones_rejected(self):
        with self.assertRaises(ValueError):
            zone("no zone row")
        row = "DefaultMallocZone_0x123 32.8M 9824K 9824K 0K 17486 5135K 4689K 48% 12"
        with self.assertRaises(ValueError):
            zone(row + "\n" + row)


if __name__ == "__main__":
    unittest.main()
