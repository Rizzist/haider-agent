#!/usr/bin/env python3
"""R4–R7 warm ABBA burst and exact timer-edge RSS/footprint snapshots.

Uses the same FakeProvider, ThrowawayProfile and 2 ms per-turn sampler as the
BASE turn_wall_harness.py. The last turn finishes before the +4.5/+5/+6/+15/+60
snapshots; no session is explicitly closed during the burst.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import statistics
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
from turnperf_support import (  # noqa: E402
    FakeProvider, ThrowawayProfile, assert_provider_ledger, assert_tool_effect,
    run_arguments, validate_jsonl, wait_session_idle,
)
sys.path.insert(0, str(HERE))
from measure import snapshot, slot_state  # noqa: E402
from measurements import timer_side_valid  # noqa: E402

OFFSETS = (0, 4.5, 5, 6, 15, 60)
H = Path("/Users/rizzist/Developer/haiderharness")


def abba(rounds: int) -> list[str]:
    order = []
    for index in range(rounds):
        order.extend(("single", "tool") if index % 2 == 0 else ("tool", "single"))
    return order


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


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
                result = profile.command(run_arguments(shape), timeout=82, observe_pid=pid)
                completed = time.monotonic_ns()
                if result.returncode or result.timed_out:
                    raise RuntimeError(f"turn {index} failed: exit={result.returncode} {result.stderr[-300:]}")
                parsed = validate_jsonl(result.stdout, shape)
                wait_session_idle(profile, parsed["session_id"])
                if shape == "tool":
                    assert_tool_effect(profile.root, case_id)
                if not provider.state.wait_idle(2):
                    raise RuntimeError("fake provider did not settle")
                ledger = provider.state.snapshot_case()
                assert_provider_ledger(ledger, shape)
                row["turns"].append({"index": index, "phase": "warmup" if index < 10 else "measured",
                                     "shape": shape, "case_id": case_id,
                                     "session_id": parsed["session_id"],
                                     "wall_ms": result.wall_ms, "client_cpu_ms": result.cpu_ms,
                                     "client_peak_rss_kib": result.child_peak_rss_kib,
                                     "daemon_peak_rss_kib": result.observed_peak_rss_kib,
                                     "combined_simultaneous_peak_rss_kib": result.combined_peak_rss_kib,
                                     "daemon_pid": result.observed_pid,
                                     "provider_requests": len(ledger)})
            row["last_completion_monotonic_ns"] = completed
            row["burst_duration_s"] = (completed - started) / 1e9
            row["distinct_sessions"] = len({turn["session_id"] for turn in row["turns"]})
            if row["distinct_sessions"] != 60:
                raise RuntimeError("warm burst did not produce 60 distinct sessions")
            for offset in OFFSETS:
                deadline = row["last_completion_monotonic_ns"] / 1e9 + offset
                remaining = deadline - time.monotonic()
                if remaining > 0:
                    time.sleep(remaining)
                if own_build_running():
                    row["own_build_overlapped"] = True
                label = str(offset).replace(".", "p")
                capture_start = time.monotonic_ns()
                snap = snapshot(args.helper, pid, args.daemon_binary,
                                args.output / f"warm-{repeat}-{label}s.json",
                                args.diagnostics_at_end and offset == 0)
                snap["capture_start_s"] = (capture_start - completed) / 1e9
                snap["actual_offset_s"] = (time.monotonic_ns() - completed) / 1e9
                snap["timer_side_valid"] = timer_side_valid(offset, snap["capture_start_s"], snap["actual_offset_s"])
                row["snapshots"][str(offset)] = snap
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
    toggles = wrapper_toggles(args.bin_dir)
    before = digest(args.daemon_binary)
    rows = []
    for repeat in range(1, args.repeats + 1):
        row = one(args, repeat)
        rows.append(row)
        (args.output / "runs.json").write_text(json.dumps(rows, indent=2) + "\n")
        print(f"warm repeat={repeat} duration={row['burst_duration_s']:.3f}s end={row['snapshots']['0']['rusage_v6']['rss_bytes']}", flush=True)
    after = digest(args.daemon_binary)
    if toggles != wrapper_toggles(args.bin_dir):
        raise RuntimeError("warm wrapper settings changed")
    report = {"schema": "rss-census-warm-v1", "binary": str(args.daemon_binary),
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
