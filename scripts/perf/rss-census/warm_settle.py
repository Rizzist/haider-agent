#!/usr/bin/env python3
"""R4–R7 warm ABBA burst and exact timer-edge RSS/footprint snapshots.

Uses the same FakeProvider, ThrowawayProfile and 2 ms per-turn sampler as the
BASE turn_wall_harness.py. The last turn finishes before the +4.5/+5/+6/+15/+60
snapshots; no session is explicitly closed during the burst.
"""

from __future__ import annotations

from run_seal import SCHEMA, completed_turn

import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
from time_units import median_mad
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
import turnperf_support  # noqa: E402
from turnperf_support import (  # noqa: E402
    FakeProvider, ThrowawayProfile, assert_provider_ledger, assert_tool_effect,
    run_arguments, wait_session_idle,
)
sys.path.insert(0, str(HERE))
from measure import program_read, sha256 as digest, snapshot, slot_state  # noqa: E402
from measurements import Unavailable, checkpoint, warm_peak  # noqa: E402

OFFSETS = (0, 4.5, 5, 6, 15, 60)
H = Path("/Users/rizzist/Developer/haiderharness")


def abba(rounds: int) -> list[str]:
    order = []
    for index in range(rounds):
        order.extend(("single", "tool") if index % 2 == 0 else ("tool", "single"))
    return order


def own_build_running() -> bool:
    target = H / "state/build-slots"
    for slot in (target / "slot-1", target / "slot-2"):
        try:
            label = (slot / "label").read_text().strip()
            pid = int((slot / "pid").read_text())
            if label.startswith("rss-census"):
                os.kill(pid, 0)
                return True
        except (FileNotFoundError, ValueError, ProcessLookupError):
            pass
    return False


def warm_command(profile, shape, pid, daemon):
    samples = []

    def sample(client):
        poll = {}
        usage = program_read(client, turnperf_support._process_usage, poll)
        poll["monotonic_ns"] = time.monotonic_ns()
        other = program_read(pid, turnperf_support._process_usage, poll, "companion_")
        if usage and usage[1]:
            poll["rss_kib"] = usage[1]
        if other and other[1]:
            poll["companion_rss_kib"] = other[1]
        samples.append(poll)

    start = time.monotonic_ns()
    result = profile.command(run_arguments(shape), timeout=82, observe_pid=pid, rss_sampler=sample)
    completed = time.monotonic_ns()
    turn = dict(pid=result.client_pid, daemon_pid=result.observed_pid, samples=samples,
                started_monotonic_ns=start, ended_monotonic_ns=completed,
                program=str((daemon.parent / "haider").resolve()), companion_program=str(daemon.resolve()))
    for name in ("daemon", "client", "combined"):
        key = ("combined_simultaneous" if name == "combined" else name) + "_peak_rss_kib"
        try:
            turn[key] = warm_peak(turn, name)
        except Unavailable as error:
            turn[key] = None
            turn.setdefault("peak_unavailable", {})[name] = str(error)
    return result, turn


def one(args: argparse.Namespace, repeat: int) -> dict:
    if own_build_running():
        raise RuntimeError("own Cargo build occupies a slot; warm memory row deferred")
    root = Path(tempfile.mkdtemp(prefix="rc.", dir="/tmp"))
    profile = None
    row = {"repeat": repeat, "root": str(root), "load_1m_start": os.getloadavg()[0],
           "slot_state_start": slot_state(),
           "turns": [], "snapshots": {}, "sandbox_bin_dir": str(args.bin_dir)}
    with FakeProvider(root / "provider-ledger.jsonl") as provider:
        try:
            profile = ThrowawayProfile(args.bin_dir, provider.base_url, root=root / "profile")
            profile.ready()
            pid, generation, _ = profile.status()
            row["pid"] = pid
            row["generation"] = generation
            order = abba(5) + abba(25)
            started = time.monotonic_ns()
            for index, shape in enumerate(order):
                case_id = provider.state.begin_case(shape)
                result, observation = warm_command(profile, shape, pid, args.daemon_binary)
                completed = observation["ended_monotonic_ns"]
                if result.returncode or result.timed_out:
                    raise RuntimeError(f"turn {index} failed: exit={result.returncode} {result.stderr[-300:]}")
                parsed = completed_turn(result.stdout, shape)
                wait_session_idle(profile, parsed["session_id"])
                if shape == "tool":
                    assert_tool_effect(profile.root, case_id)
                if not provider.state.wait_idle(2):
                    raise RuntimeError("fake provider did not settle")
                ledger = provider.state.snapshot_case()
                assert_provider_ledger(ledger, shape)
                row["turns"].append({"index": index, "phase": "warmup" if index < 10 else "measured",
                                     "shape": shape, "case_id": case_id,
                                     "session_id": parsed["session_id"], "run_id": parsed["run_id"],
                                     "wall_ms": result.wall_ms, "client_cpu_ms": result.cpu_ms,
                                     **observation,
                                     "provider_requests": len(ledger)})
            row["last_completion_monotonic_ns"] = completed
            row["burst_duration_ns"] = completed - started
            row["distinct_sessions"] = len({turn["session_id"] for turn in row["turns"]})
            if row["distinct_sessions"] != 60 or len({t["run_id"] for t in row["turns"]}) != 60:
                raise RuntimeError("warm burst did not produce 60 distinct sessions")
            for offset in OFFSETS:
                remaining = (completed + int(offset * 10**9) - time.monotonic_ns()) / 10**9
                if remaining > 0:
                    time.sleep(remaining)
                if own_build_running():
                    row["own_build_overlapped"] = True
                label = str(offset).replace(".", "p")
                capture_start = time.monotonic_ns()
                snap = snapshot(args.helper, pid, args.daemon_binary,
                                args.output / f"warm-{repeat}-{label}s.json",
                                args.diagnostics_at_end and offset == 0)
                if "rusage_v6" in snap:
                    row.setdefault("start_ticks", snap["rusage_v6"]["start_ticks"])
                row["snapshots"][str(offset)] = checkpoint(snap, offset, completed, capture_start, time.monotonic_ns())
            (args.output / f"provider-ledger-{repeat}.json").write_text(
                json.dumps(provider.state.read_disk_ledger(), indent=2) + "\n")
            row["load_1m_end"] = os.getloadavg()[0]
            row["slot_state_end"] = slot_state()
            row["outcome"] = "PASS"
            return row
        finally:
            if profile is not None:
                for log_path in profile.profile.rglob("*.log"):
                    if log_path.is_file():
                        destination = args.output / f"daemon-{repeat}-{log_path.name}"
                        shutil.copy2(log_path, destination)
                        row.setdefault("daemon_logs", []).append(str(destination))
                profile.dispose(observed_pid=row.get("pid"))
                row["cleanup"] = "exact_profile_stopped"
            shutil.rmtree(root)
            row["scratch_removed"] = True


def wrapper_toggles(directory: Path) -> dict:
    """Read the actual fixed assignments from measure.write_wrappers."""
    def settings(name):
        lines = (directory / name).read_text().splitlines()
        return dict(token.split("=", 1) for line in lines if line.startswith("export ")
                    for token in shlex.split(line)[1:] if token.startswith("HAIDER_RSS_CENSUS_"))

    toggles = settings("haiderd")
    if settings("haider") != toggles:
        raise ValueError("CLI and daemon wrapper settings disagree")
    return toggles


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--daemon-binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--diagnostics-at-end", action="store_true",
                        help="separate slow footprint/vmmap probes at R4 end only")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    os.environ["HAIDER_RSS_CENSUS_NATIVE_ONLY"] = "1"
    toggles = wrapper_toggles(args.bin_dir)
    before = digest(args.daemon_binary)
    rows = []
    for repeat in range(1, args.repeats + 1):
        row = one(args, repeat)
        rows.append(row)
        (args.output / "runs.json").write_text(json.dumps(rows, indent=2) + "\n")
        end = row["snapshots"]["0"]
        print(f"warm repeat={repeat} duration={row['burst_duration_ns']}ns end={end.get('unavailable') or end['rusage_v6']['rss_bytes']}", flush=True)
    after = digest(args.daemon_binary)
    if toggles != wrapper_toggles(args.bin_dir):
        raise RuntimeError("warm wrapper settings changed")
    report = {"schema": SCHEMA["warm"], "binary": str(args.daemon_binary),
              "sha256_before": before, "sha256_after": after, "hashes_unchanged": before == after,
              "turn_harness_source": str(REPO / "scripts/qa-gate/turn_wall_harness.py"),
              "repeats": args.repeats, "warmups_per_shape": 5, "measured_per_shape": 25,
              "order": "ABBA", "sessions_per_burst": 60, "toggles": toggles, "snap_offsets_s": OFFSETS,
              "rows": rows}
    report["rss_by_offset"] = {str(offset): median_mad([
        row["snapshots"][str(offset)]["rusage_v6"]["rss_bytes"] for row in rows])
        for offset in OFFSETS if all(row["snapshots"][str(offset)]["timer_side_valid"] for row in rows)}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if before != after:
        raise RuntimeError("binary hash changed during warm measurement")


if __name__ == "__main__":
    main()
