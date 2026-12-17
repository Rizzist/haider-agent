"""Region parsing controls for shared-page and category accounting."""

from pathlib import Path
import unittest

import snapshot


FIELDS = "address\tsize_bytes\tresident_bytes\tprivate_resident_bytes\tshared_resident_bytes\tdirtied_bytes\tprotection\tmax_protection\tuser_tag\tshare_mode\toffset\tpath"


class SnapshotTests(unittest.TestCase):
    def test_shared_cache_counters_remain_non_additive(self):
        raw = ("# pid=1 capture_wall_ns=1 rss_bytes=1048576 footprint_bytes=524288 user_cpu_ns=0 system_cpu_ns=0\n"
               + FIELDS + "\n"
               + "0x0\t10000000\t10000000\t0\t10000000\t0\t5\t5\t0\t1\t0\t/tmp/haiderd\n"
               + "0x1000000\t262144\t262144\t262144\t0\t262144\t3\t3\t2\t1\t0\t\n# end 2\n")
        result = snapshot.parse_regions(raw, Path("/tmp/haiderd"))
        self.assertEqual(result["resident_components_bytes"]["image_text"], 10_000_000)
        self.assertLess(result["region_residual_to_rss_bytes"], 0)
        self.assertEqual(result["private_components_bytes"]["malloc"], 262_144)
        self.assertEqual(result["rss_minus_footprint_bytes"], 524_288)
        self.assertEqual(result["private_residual_to_footprint_bytes"], 262_144)

    def test_stack_and_sqlite_tags_are_disjoint(self):
        row = {key: "" for key in FIELDS.split("\t")}
        row.update(user_tag="30", path="", protection="3")
        self.assertEqual(snapshot.classify(row, Path("/tmp/haiderd")), "stacks")
        row.update(user_tag="2", path="/tmp/store.sqlite-shm")
        self.assertEqual(snapshot.classify(row, Path("/tmp/haiderd")), "sqlite_shm")


if __name__ == "__main__":
    unittest.main()
