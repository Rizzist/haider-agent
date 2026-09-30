"""Quiet cleanup must distinguish the census request from another lane."""

import json
from pathlib import Path
import tempfile
import unittest

from final_checks import quiet_request_not_owned


class QuietCleanupTests(unittest.TestCase):
    def test_crash_before_close_record_still_detects_own_request(self):
        with tempfile.TemporaryDirectory() as root:
            raw = Path(root)
            marker = raw / "marker"
            request = "quiet-gate-v1\nrequest_id=973-rss-census-test\n"
            (raw / "quiet-request-copy.txt").write_text(request)
            marker.write_text(request)
            self.assertFalse(quiet_request_not_owned(raw, marker))
            marker.write_text("quiet-gate-v1\nrequest_id=another-lane\n")
            self.assertTrue(quiet_request_not_owned(raw, marker))

    def test_own_request_requires_completion(self):
        with tempfile.TemporaryDirectory() as root:
            raw = Path(root)
            marker = raw / "marker"
            (raw / "quiet-close-new.json").write_text(json.dumps({
                "owned": True, "request_id": "973-rss-census-test"}))
            marker.write_text("quiet-gate-v1\nrequest_id=973-rss-census-test\n")
            self.assertFalse(quiet_request_not_owned(raw, marker))
            marker.unlink()
            self.assertTrue(quiet_request_not_owned(raw, marker))

    def test_other_lane_request_is_not_owned(self):
        with tempfile.TemporaryDirectory() as root:
            raw = Path(root)
            marker = raw / "marker"
            marker.write_text("quiet-gate-v1\nrequest_id=another-lane\n")
            self.assertTrue(quiet_request_not_owned(raw, marker))
            (raw / "quiet-close-new.json").write_text(json.dumps({
                "owned": True, "request_id": "973-rss-census-test"}))
            self.assertTrue(quiet_request_not_owned(raw, marker))
            (raw / "quiet-close-new.json").write_text(json.dumps({
                "owned": False, "request_id": "another-lane"}))
            self.assertTrue(quiet_request_not_owned(raw, marker))


if __name__ == "__main__":
    unittest.main()
