"""A/B contrasts retain byte ownership and both binary identities."""

from fractions import Fraction
import unittest

from ab_materialize import contrast
from reconcile import check_entry


def endpoint(name, total, footprint, sha):
    return {"id": name, "row": "R8", "basis": "footprint_bridge",
            "total_bytes": total, "n": 5, "range_bytes": 16384,
            "status": "UNRESOLVED", "binary_sha256": sha,
            "components": [{"name": "physical_footprint", "bytes": footprint},
                           {"name": "rss_minus_footprint", "bytes": total - footprint}]}


class AbContrastTests(unittest.TestCase):
    def test_binary_identity_and_bridge_arithmetic(self):
        left = endpoint("left", 30 << 20, 10 << 20, "a" * 64)
        right = endpoint("right", 34 << 20, 13 << 20, "b" * 64)
        result = contrast("arm-delta", left, right)
        check_entry(result, delta=True)
        self.assertEqual(result["total_bytes"], 4 << 20)
        self.assertEqual(result["residual_bytes"], 0)
        self.assertEqual([e["binary_sha256"] for e in result["endpoints"]], ["a"*64, "b"*64])
        self.assertEqual(result["status"], "UNRESOLVED")

    def test_width_division_keeps_fractional_bytes(self):
        left = endpoint("w4", 30 << 20, 10 << 20, "a" * 64)
        right = endpoint("w8", (34 << 20) + 1, (13 << 20) + 1, "a" * 64)
        result = contrast("marginal", left, right, 4)
        check_entry(result, delta=True)
        self.assertEqual(Fraction(result["total_bytes"]), (1 << 20) + Fraction(1, 4))
        self.assertEqual(result["residual_bytes"], 0)
        reverse = contrast("reverse", right, left, 4)
        self.assertEqual(Fraction(reverse["total_bytes"]), -Fraction(result["total_bytes"]))
        slopes = contrast("slopes", result, reverse)
        check_entry(slopes, delta=True)
        self.assertEqual(Fraction(slopes["total_bytes"]), -(2 << 20) - Fraction(1, 2))
        self.assertEqual(len(slopes["endpoints"]), 4)


if __name__ == "__main__":
    unittest.main()
