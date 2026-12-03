from __future__ import annotations
import json
from pathlib import Path
import tempfile
import unittest

from phase_attribution import COUNTERS, partition, read_records, summarize


def record(phase, start, end, cpu=0, waiting=False):
    return {"phase": phase, "start_ns": start, "end_ns": end,
            "cpu_ns": cpu, "waiting": waiting, "pid": 1}


class PhaseAttributionTests(unittest.TestCase):
    def build(self, records, **kwargs):
        return partition(records, start_ns=100, end_ns=200, cpu_ns=50,
                         expected_pids=[1], available_pids=[1], **kwargs)

    def test_overlap_waits_and_residual_reconcile_exactly(self):
        result = self.build([record("rpc", 110, 190, waiting=True),
                             record("store_journal", 120, 150, 20),
                             record("projection_digest", 125, 130, 5)])
        self.assertEqual(result["detail"]["rpc"]["wall_ns"], 50)
        self.assertEqual(result["detail"]["store_journal"]["wall_ns"], 25)
        self.assertEqual(result["detail"]["projection_digest"]["wall_ns"], 5)
        self.assertEqual(result["residual"], {"wall_ns": 20, "cpu_ns": 25})
        for key in ("wall_ns", "cpu_ns"):
            self.assertEqual(sum(row[key] or 0 for row in result["phases"].values())
                             + result["residual"][key], result["total"][key])

    def test_cpu_overcount_is_error_never_clamped(self):
        with self.assertRaisesRegex(ValueError, "exceeds independent total"):
            self.build([record("store_journal", 110, 190, 51)])

    def test_boundary_cpu_is_not_prorated_and_other_processes_are_excluded(self):
        other = {**record("store_journal", 110, 190, 50), "pid": 2}
        result = self.build([record("rpc", 90, 150, 30), other])
        self.assertEqual(result["boundary_cpu_records"], 1)
        self.assertEqual(result["residual"]["cpu_ns"], 50)
        self.assertEqual(result["residual"]["wall_ns"], 50)

    def test_cold_unknown_loader_is_not_a_fake_zero(self):
        result = self.build([record("rpc", 105, 106), record("provider_assembly", 110, 150, 10)], cold=True)
        self.assertIsNone(result["phases"]["dynamic_link"]["cpu_ns"])
        self.assertEqual(result["phases"]["first_request"]["cpu_ns"], 10)
        self.assertEqual(result["residual"], {"wall_ns": 59, "cpu_ns": 40})

    def test_cold_startup_mutations_are_not_called_first_request(self):
        result = self.build([record("store_journal", 105, 110, 5),
                             record("rpc", 120, 130, 5),
                             record("teardown", 180, 190, 5),
                             record("completion_render", 190, 195, 5)], cold=True)
        self.assertEqual(result["phases"]["first_request"]["cpu_ns"], 5)
        self.assertEqual(result["excluded_cold_request_records"], 2)
        self.assertEqual(len(result["records"]), 4)

    def test_lockdown_binding_is_visible_in_cold_and_warm_attribution(self):
        records = [record("rpc", 105, 190, waiting=True),
                   record("turn_setup", 110, 180, 20),
                   record("lockdown_bind_activate", 130, 145, 7)]
        warm = self.build(records)
        cold = self.build(records, cold=True)

        self.assertEqual(warm["detail"]["lockdown_bind_activate"]["wall_ns"], 15)
        self.assertEqual(cold["phases"]["lockdown_bind_activate"]["wall_ns"], 15)
        self.assertEqual(cold["phases"]["lockdown_bind_activate"]["cpu_ns"], 7)

    def test_independent_reaped_cpu_is_separate_from_thread_scopes(self):
        result = self.build([record("tool_dispatch", 110, 150, 20)], reaped_children_cpu_ns=15)
        self.assertEqual(result["phases"]["daemon_reaped_children"]["cpu_ns"], 15)
        self.assertEqual(result["phases"]["daemon_reaped_children"]["wall_ns"], 0)
        self.assertEqual(result["residual"]["cpu_ns"], 15)

    def test_missing_binary_trace_is_visible(self):
        result = partition([], start_ns=100, end_ns=200, cpu_ns=50,
                           expected_pids=[1, 2], available_pids=[1])
        self.assertEqual(result["status"], "missing_process_traces")
        self.assertEqual(result["missing_pids"], [2])
        self.assertEqual(result["residual"], result["total"])

    def test_pooled_summary_adds_even_when_phase_medians_would_not(self):
        maps = [self.build([record("rpc", 100, 180, 40)]),
                self.build([record("store_journal", 120, 200, 35)])]
        summary = summarize(maps)
        for key in ("wall_ns", "cpu_ns"):
            self.assertEqual(sum(row[key] or 0 for row in summary["phases"].values())
                             + summary["residual"][key], summary["total"][key])

    def test_cas_counters_and_nested_wall_are_attributed_per_turn(self):
        cas = record("cas_reverify", 120, 150, 15)
        cas["counters"] = {
            "bytes_read": 131_072,
            "blocks_hashed": 2,
            "reverify_calls": 3,
        }
        result = self.build([record("store_access", 110, 180, 20), cas])
        self.assertEqual(result["detail"]["cas_reverify"]["wall_ns"], 30)
        self.assertEqual(result["detail"]["store_access"]["wall_ns"], 40)
        self.assertEqual(result["detail"]["cas_reverify"]["bytes_read"], 131_072)
        self.assertEqual(result["detail"]["cas_reverify"]["blocks_hashed"], 2)
        self.assertEqual(result["detail"]["cas_reverify"]["reverify_calls"], 3)

    def test_store_subscopes_partition_the_generic_bucket_and_keep_counters(self):
        reducer = record("store_query_reducer", 120, 180, 5)
        reducer["counters"] = {
            "rows_read": 7,
            "payload_bytes": 65_536,
            "events_decoded": 7,
        }
        result = self.build([
            record("store_access", 110, 190, 5),
            record("store_other", 115, 185, 5),
            reducer,
            record("store_event_decode", 130, 170, 5),
        ])
        self.assertEqual(result["detail"]["store_access"]["wall_ns"], 10)
        self.assertEqual(result["detail"]["store_other"]["wall_ns"], 10)
        self.assertEqual(result["detail"]["store_query_reducer"]["wall_ns"], 20)
        self.assertEqual(result["detail"]["store_event_decode"]["wall_ns"], 40)
        self.assertEqual(result["detail"]["store_query_reducer"]["rows_read"], 7)
        self.assertEqual(
            result["detail"]["store_query_reducer"]["payload_bytes"], 65_536
        )
        self.assertEqual(result["detail"]["store_query_reducer"]["events_decoded"], 7)

    def test_store_caller_splits_query_and_decode_without_double_counting_wall(self):
        query = record("store_query_reducer", 120, 180, 5)
        query["store_caller"] = "actor_narrative"
        query["counters"] = {"rows_read": 7, "payload_bytes": 65_536}
        decode = record("store_event_decode", 130, 170, 6)
        decode["store_caller"] = "actor_narrative"
        decode["counters"] = {
            "rows_read": 7,
            "payload_bytes": 65_536,
            "events_decoded": 7,
        }
        result = self.build([query, decode])
        caller = result["store_callers"]["actor_narrative"]
        self.assertEqual(caller["store_query_reducer"]["records"], 1)
        self.assertEqual(caller["store_query_reducer"]["wall_ns"], 20)
        self.assertEqual(caller["store_event_decode"]["wall_ns"], 40)
        self.assertEqual(caller["store_event_decode"]["events_decoded"], 7)

    def test_store_lock_wait_yields_wall_to_active_holder(self):
        result = self.build([
            record("store_owner_lock_wait", 110, 190, waiting=True),
            record("store_event_decode", 130, 170, 5),
        ])
        self.assertEqual(result["detail"]["store_owner_lock_wait"]["wall_ns"], 40)
        self.assertEqual(result["detail"]["store_owner_lock_wait"]["cpu_ns"], 0)
        self.assertEqual(result["detail"]["store_event_decode"]["wall_ns"], 40)
        self.assertEqual(result["residual"]["wall_ns"], 20)

    def test_run_status_and_checkpoint_scopes_keep_store_residual_exclusive(self):
        records = [record("turn_control", 100, 200, 1),
                   record("run_status", 110, 190, 2),
                   record("store_other", 120, 180, 3),
                   record("store_run_journal", 130, 160, 4),
                   record("store_projection_checkpoint", 170, 180, 5)]
        result = partition(records, start_ns=100, end_ns=200, cpu_ns=20,
                           expected_pids=[1], available_pids=[1])
        detail = result["detail"]
        self.assertEqual(detail["store_run_journal"]["wall_ns"], 30)
        self.assertEqual(detail["store_projection_checkpoint"]["wall_ns"], 10)
        self.assertEqual(detail["store_other"]["wall_ns"], 20)
        self.assertEqual(detail["run_status"]["wall_ns"], 20)
        self.assertEqual(detail["turn_control"]["wall_ns"], 20)
        self.assertEqual(result["residual"]["wall_ns"], 0)

    def test_event_cache_and_catalog_work_preserve_unmeasured_gaps(self):
        records = [record("tool_catalog", 110, 130, 2),
                   record("store_other", 130, 180, 3),
                   record("observe_admission", 140, 150, 4),
                   record("event_encode", 150, 170, 5),
                   record("event_decode", 160, 170, 6)]
        result = self.build(records)
        detail = result["detail"]
        self.assertEqual(detail["tool_catalog"]["wall_ns"], 20)
        self.assertEqual(detail["observe_admission"]["wall_ns"], 10)
        self.assertEqual(detail["event_encode"]["wall_ns"], 10)
        self.assertEqual(detail["event_decode"]["wall_ns"], 10)
        self.assertEqual(detail["store_other"]["wall_ns"], 20)
        self.assertEqual(result["residual"]["wall_ns"], 30)

    def test_provider_view_phases_name_view_work_inside_turn_scopes(self):
        # 973 r6: prompt-history compile and request shaping inside the broad
        # turn scopes are provider-view work; nested store scopes stay exact.
        result = self.build([record("turn_control", 100, 200, 10),
                             record("provider_view_compile", 110, 160, 20),
                             record("store_event_decode", 120, 130, 5),
                             record("provider_view_request", 170, 180, 5),
                             record("store_journal", 185, 190, 5)])
        detail = result["detail"]
        self.assertEqual(detail["provider_view_compile"]["wall_ns"], 40)
        self.assertEqual(detail["store_event_decode"]["wall_ns"], 10)
        self.assertEqual(detail["provider_view_request"]["wall_ns"], 10)
        self.assertEqual(detail["store_journal"]["wall_ns"], 5)
        self.assertEqual(detail["turn_control"]["wall_ns"], 35)
        priority = result["wall_priority_low_to_high"]
        for broad in ("turn_control", "turn_setup", "provider_assembly"):
            self.assertLess(priority.index(broad), priority.index("provider_view_compile"))
        for store in ("store_other", "store_journal", "store_event_decode", "store_provider_view"):
            self.assertLess(priority.index("provider_view_request"), priority.index(store))

    def test_reader_attributes_snapshot_point_reads_to_frozen_caller(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            header = {"schema": 4, "pid": 1, "dropped": 0, "records": 1,
                      "clock": "CLOCK_MONOTONIC",
                      "cpu_clock": "CLOCK_THREAD_CPUTIME_ID"}
            row = record("store_query_point", 120, 150, 5)
            row.pop("pid")
            row.update(store_caller="session_hub_rpc", counters={"rows_read": 2})
            path = root / "phase-1.jsonl"
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            records, _ = read_records(root)
            result = self.build(records)
            point = result["store_callers"]["session_hub_rpc"]["store_query_point"]
            self.assertEqual(point["rows_read"], 2)
            self.assertEqual(point["wall_ns"], 30)
            self.assertEqual(point["cpu_ns"], 5)
            self.assertEqual(result["residual"], {"wall_ns": 70, "cpu_ns": 45})

            header["schema"] = 3
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            with self.assertRaisesRegex(ValueError, "invalid store caller"):
                read_records(root)

    def test_reader_rejects_dropped_records_and_cpu_on_waits(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "phase-1.jsonl"
            header = {"schema": 1, "pid": 1, "dropped": 1, "records": 0, "clock": "CLOCK_MONOTONIC",
                      "cpu_clock": "CLOCK_THREAD_CPUTIME_ID"}
            path.write_text(json.dumps(header) + "\n")
            with self.assertRaisesRegex(ValueError, "truncated"):
                read_records(root)
            header["dropped"] = 0
            header["records"] = 1
            path.write_text(json.dumps(header) + "\n")
            with self.assertRaisesRegex(ValueError, "truncated"):
                read_records(root)
            row = record("rpc", 1, 2, 1, True)
            row.pop("pid")
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            with self.assertRaisesRegex(ValueError, "wait interval charged CPU"):
                read_records(root)

    def test_reader_accepts_v1_without_counters_and_requires_them_later(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "phase-1.jsonl"
            header = {"schema": 1, "pid": 1, "dropped": 0, "records": 1,
                      "clock": "CLOCK_MONOTONIC",
                      "cpu_clock": "CLOCK_THREAD_CPUTIME_ID"}
            row = record("rpc", 1, 2)
            row.pop("pid")
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            records, _ = read_records(root)
            self.assertEqual(records[0]["counters"], dict.fromkeys(COUNTERS, 0))
            for schema in (2, 3, 4):
                header["schema"] = schema
                path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
                with self.assertRaisesRegex(ValueError, f"v{schema} record has no counters"):
                    read_records(root)

    def test_reader_accepts_only_frozen_v4_store_callers_on_store_pages(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "phase-1.jsonl"
            header = {"schema": 4, "pid": 1, "dropped": 0, "records": 1,
                      "clock": "CLOCK_MONOTONIC",
                      "cpu_clock": "CLOCK_THREAD_CPUTIME_ID"}
            row = record("store_event_decode", 1, 2)
            row.pop("pid")
            row["counters"] = {}
            row["store_caller"] = "prompt_history"
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            records, _ = read_records(root)
            self.assertEqual(records[0]["store_caller"], "prompt_history")

            row["store_caller"] = "user-controlled"
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            with self.assertRaisesRegex(ValueError, "invalid store caller"):
                read_records(root)

            row["store_caller"] = "prompt_history"
            row["phase"] = "rpc"
            path.write_text(json.dumps(header) + "\n" + json.dumps(row) + "\n")
            with self.assertRaisesRegex(ValueError, "invalid store caller"):
                read_records(root)

    def test_json_cli_enables_phases_and_explicit_off_is_available(self):
        from turn_wall_harness import _arguments
        self.assertTrue(_arguments(["--bin-dir", "/tmp/bin"]).phases)
        self.assertFalse(_arguments(["--bin-dir", "/tmp/bin", "--no-phases"]).phases)
