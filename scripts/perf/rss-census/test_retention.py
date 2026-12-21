"""Guard the cost of the optional trace and keep it outside RSS arithmetic."""

import json
from pathlib import Path
import runpy
import tempfile
import unittest

from measurements import Group, number
from reconcile import check_entry, ReconciliationError
from test_reconcile import cell

PERF = Path(__file__).resolve().parents[1]


class RetentionTests(unittest.TestCase):
    def test_policy_charges_and_unknowns_are_diagnostics(self):
        loader = runpy.run_path(str(PERF / "daemon-footprint-budget.py"))["retention_trace"]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace.log"
            for value in (0, 1, 2**53 + 1):
                prompt = {"body_policy_charge_bytes": value, "envelope_policy_charge_bytes": value,
                          "projection_policy_charge_bytes": 0}
                detail = {"retained_reply_text_bytes": None}
                event = {"prompt": prompt, "rss_census": {"prompt_detail": detail,
                         "sqlite_memory_used_bytes": None, "tokio_worker_threads_configured": None}}
                path.write_text("haider_retention " + json.dumps(event) + "\n")
                self.assertEqual(loader(path), [event])
                observation = Group(loader(path))
                for keys in (("sqlite_memory_used_bytes",), ("tokio_worker_threads_configured",),
                             ("prompt_detail", "retained_reply_text_bytes")):
                    report = observation.map(lambda row: number(row, "rss_census", *keys))
                    self.assertTrue(report.format("bytes").startswith("unavailable"))
                self.assertTrue(observation.map(lambda row: number(
                    row, "prompt", "projection_policy_charge_bytes")).format("bytes").startswith("0.00"))
                entry = dict(cell(), non_additive=event)
                check_entry(entry)
                for key in prompt:
                    with self.assertRaises(ReconciliationError):
                        check_entry(dict(entry, components=entry["components"] + [{"name": key, "bytes": 0}]))
