"""Small fake process boundaries for the collector failure paths."""

import io
import json
from contextlib import redirect_stdout
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch, MagicMock

import conformance_rounds
import snapshot
from test_snapshot import FIELDS
import tui_image
import tui_live_short as live
import warm_settle as warm


def jsonl(session, run, follow=False, terminal_session=None, terminal_run=None):
    return "\n".join(map(json.dumps, [
        dict(event="accepted", session_id=session, head_seq=2, run_id=run),
        dict(session_id=terminal_session or session, seq=3 if follow else 2,
             run_id=terminal_run or run, payload=dict(type="run_state", state="done",
                                                      terminal_kind="done")),
    ]))


def command(stdout):
    return SimpleNamespace(stdout=stdout, stderr="", timed_out=False, returncode=0,
                           cpu_ms=7, wall_ms=12, child_peak_rss_kib=20,
                           observed_peak_rss_kib=30, combined_peak_rss_kib=40,
                           observed_pid=42, client_pid=43, argv=[])


class CollectorTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.args = SimpleNamespace(output=self.root, bin_dir=self.root, helper=None,
                                    image=False, daemon_binary=self.root / "haiderd", diagnostics_at_end=False)

    def fake_profile(self, module):
        def replace(name, **kwargs):
            p = patch.object(module, name, **kwargs)
            self.addCleanup(p.stop)
            return p.start()

        profile = replace("ThrowawayProfile").return_value
        profile.status.return_value = (42, 0, {})
        profile.root = self.root
        profile.profile = self.root
        profile.haider = self.root / "fixture"
        profile.haider.write_text("test launcher")
        replace("slot_state", return_value={})
        replace("wait_session_idle")
        if module is tui_image:
            provider = replace("FakeAnthropic")
        else:
            provider = replace("FakeProvider")
            provider.return_value.__enter__.return_value.state.read_disk_ledger.return_value = []
            replace("assert_provider_ledger")
        return profile, provider.return_value.__enter__.return_value

    def test_10_excessive_json_depth_is_a_missing_round(self):
        path = self.root / "round.json"
        path.write_text("[" * 2000 + "]" * 2000)
        self.assertEqual(conformance_rounds.round_result(path)["large_reply"]["status"], "MISSING")

    def test_11_extensions_cannot_overwrite_counters(self):
        raw = ("# pid=1 capture_wall_ns=1 rss_bytes=16 footprint_bytes=8 user_cpu_ns=1 "
               "system_cpu_ns=1 future=rss_bytes=99\n" + FIELDS +
               "\n0x0\t16\t16\t8\t8\t0\t5\t5\t0\t1\t0\t/tmp/haiderd\n# end 1\n")
        self.assertEqual(snapshot.parse_regions(raw, self.root)["rusage_v6"]["rss_bytes"], 16)
        for text in (raw.replace("pid=1", "pid=2"), raw.replace("future=", ""),
                     raw.replace("rss_bytes=16", "rss_bytes=16x")):
            with self.assertRaises(ValueError):
                snapshot.parse_regions(text, self.root, 1)

    def test_12_failed_image_keeps_prior_rows(self):
        profile, provider = self.fake_profile(tui_image)
        (self.root / "providers.json").write_text('{"providers":[{}]}')
        profile.command.return_value = command(jsonl("wanted", "one"))
        provider.requests = [{"image_blocks": [{"decoded_sha256": "png"}]}]

        def probe(_, session, args, index):
            if index == 2:
                provider.requests = []
            (self.root / f"tui-{index}-pty.txt").write_text("[+1 describe this local image")
            return {"sampled_peak_rss_bytes": 1}

        argv = ["collector", "--bin-dir", ".", "--tui-binary", "test", "--helper", "test",
                "--output", str(self.root), "--repeats", "3"]
        with patch.object(sys, "argv", argv), patch.object(live, "digest", return_value="abc"), \
                patch.object(tui_image, "write_png", return_value=dict(path="a", sha256="png")), \
                patch.object(tui_image, "workload_timing", return_value={}), \
                patch.object(tui_image, "pty_probe", probe), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "exact PNG"):
                tui_image.main()
        rows = json.loads((self.root / "runs.json").read_text())
        self.assertEqual([r["repeat"] for r in rows], [1, 2, 3])
        self.assertEqual([r["outcome"] for r in rows], ["PASS", "PASS", "FAIL"])
        self.assertTrue(all(r["scratch_removed"] for r in rows))

    def test_13_followup_uses_accepted_and_terminal_identity(self):
        profile, _ = self.fake_profile(live)
        first = command(jsonl("wanted", "one"))
        last = command(jsonl("wanted", "three", True))
        with patch.object(live, "pty_probe", return_value={}), patch.object(live, "workload_timing"):
            for text in (jsonl("other", "two", True),
                         jsonl("wanted", "two", True, terminal_session="other"),
                         jsonl("wanted", "two", True, terminal_run="other")):
                profile.command.side_effect = [first, command(text), last]
                with self.subTest(text=text), self.assertRaisesRegex(RuntimeError, "session|run"):
                    live.one(self.args, 1)
            profile.command.side_effect = [first, command(jsonl("wanted", "two", True)), last]
            self.assertEqual(live.one(self.args, 1)["session_id"], "wanted")

    def test_14_ledger_delay_cannot_move_timer_origin(self):
        profile, provider = self.fake_profile(warm)
        profile.command.side_effect = [command(jsonl(str(i), str(i))) for i in range(60)]
        clock = MagicMock()
        now = [1_000_000_000]

        def advance(s):
            now[0] += round(s * 1e9)

        clock.monotonic_ns.side_effect = lambda: now[0]
        clock.monotonic.side_effect = lambda: now[0] / 1e9
        clock.sleep.side_effect = advance
        provider.state.read_disk_ledger.side_effect = lambda: advance(.6)
        with patch.object(warm, "time", clock), patch.object(warm, "own_build_running", return_value=False), \
                patch.object(warm, "assert_tool_effect"), patch.object(warm, "snapshot", side_effect=lambda *a: {}):
            row = warm.one(self.args, 1)
        self.assertEqual(row["last_completion_monotonic_ns"], 1_000_000_000)
        self.assertEqual(row["snapshots"]["4.5"]["capture_start_s"], 4.5)
        self.assertLess(row["snapshots"]["4.5"]["actual_offset_s"], 5)
