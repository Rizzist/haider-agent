"""Feature trace totals must agree with its per-session detail."""

import copy
import unittest

from feature_trace_summary import snapshot


def record():
    prompt = {"sessions": 1, "per_session": [{"compiled_projection_message_bytes_estimate": 10,
                                                "decoded_body_bytes_estimate": 20,
                                                "node_spine_bytes_estimate": 30,
                                                "index_slots_bytes_lower_bound": 40,
                                                "reply_text_live_bytes_non_additive": 5}]}
    prompt.update({key: value for key, value in prompt["per_session"][0].items()})
    return {"phase": "compacted", "session_id": "s1", "head_seq": 1,
            "observe_bytes": 3, "observe_session_bytes": 2, "attachments": 0,
            "rss_census": {"prompt_detail": prompt,
                           "turn_setup_detail": {"entries": 1,
                                                 "entry_struct_bytes_lower_bound": 8,
                                                 "per_session": [{"session_id": "s1", "entries": 1,
                                                                  "entry_struct_bytes_lower_bound": 8}]},
                           "warm_projection_detail": {"entries": 1,
                                                      "entry_struct_bytes_lower_bound": 16,
                                                      "per_session": [{"session_id": "s1", "entries": 1,
                                                                       "entry_struct_bytes_lower_bound": 16}]},
                           "tool_pack_detail": {"entries": 1},
                           "attachments_owner_struct_bytes_estimate": 0,
                           "attachments_total_count": 0,
                           "attachments_total_owner_struct_bytes_estimate": 0,
                           "sqlite_memory_used_bytes": 7,
                           "tokio_worker_threads_configured": 4,
                           "tokio_blocking_threads_observed": None,
                           "stack_committed_bytes_from_regions": None,
                           "allocator_default_zone": {"zone": "default",
                                                      "size_in_use_bytes": 100,
                                                      "size_allocated_bytes": 200}}}


class FeatureTraceSummaryTests(unittest.TestCase):
    def test_unmeasured_retention_is_distinct_from_zero(self):
        trace = record()
        fields = ("quota_wait_and_partial_reply_bytes", "run_provider_selection_fold_bytes",
                  "usage_meter_cache_and_flight_bytes", "account_lifecycle_and_catalog_cache_bytes",
                  "delivery_queue_and_deferred_reply_bytes", "tool_registry_discovery_definition_bytes")
        for field in fields:
            with self.subTest(field=field):
                self.assertIsNone(snapshot(trace)[field])  # Older trace without the field.
                trace["rss_census"][field] = None
                self.assertIsNone(snapshot(trace)[field])
                trace["rss_census"][field] = 0
                self.assertEqual(snapshot(trace)[field], 0)

    def test_allocator_slack_and_overlap_are_explicit(self):
        result = snapshot(record())
        self.assertEqual(result["allocator_default_zone_free_but_allocated_bytes"], 100)
        self.assertEqual(result["reply_arenas_live_bytes_non_additive"], 5)
        self.assertIn("Do not sum", result["non_additive_notice"])

    def test_mismatched_per_session_total_rejected(self):
        bad = copy.deepcopy(record())
        bad["rss_census"]["prompt_detail"]["decoded_body_bytes_estimate"] = 21
        with self.assertRaisesRegex(ValueError, "per-session decoded_body"):
            snapshot(bad)

    def test_mismatched_reduction_session_total_rejected(self):
        bad = copy.deepcopy(record())
        bad["rss_census"]["turn_setup_detail"]["entries"] = 2
        with self.assertRaisesRegex(ValueError, "turn setup per-session entries"):
            snapshot(bad)


if __name__ == "__main__":
    unittest.main()
