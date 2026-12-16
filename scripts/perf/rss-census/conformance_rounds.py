#!/usr/bin/env python3
"""Repeat the installed B conformance suite for R2/R3 under sandbox wrappers."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys

from measure import slot_state

BENCH = Path("/Users/rizzist/Developer/haiderharness/tools/haidercode-web")
ADAPTER = Path("/Users/rizzist/Developer/haiderharness/state/evidence/972-install/6-postinstall-bench-b/raw/adapters/haider-agent/adapter.toml")
LARGE = "patch_when_stdout_truncated"
NO_TOOL = {"exact_model_and_endpoint", "allowed_request_paths", "streamed_text",
           "structured_terminal_success", "no_interactive_prompt"}


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


def round_result(path: Path) -> dict:
    """Include failed rounds in both the checkpoint and the final report."""
    missing = {"status": "MISSING", "reason": "missing report"}
    try:
        report = json.loads(path.read_text())
    except FileNotFoundError:
        return {"large_reply": missing}
    except (OSError, ValueError, RecursionError):
        return {"large_reply": {**missing, "reason": "invalid report"}}
    cases = report.get("cases") if isinstance(report, dict) else None
    if not isinstance(cases, list):
        return {"large_reply": {**missing, "reason": "invalid cases"}}
    named = {}
    for case in cases:
        if isinstance(case, dict) and isinstance(case.get("name"), str):
            name = case["name"]
            named[name] = case if name not in named else {**missing, "reason": "duplicate case"}
    return {
        "status_set": {name: case.get("status") for name, case in named.items()},
        "large_reply": named.get(LARGE, {**missing, "reason": "missing case"}),
        "no_tool": {name: named[name] for name in NO_TOOL if name in named},
        "overall": report.get("overall"),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--executable", type=Path, required=True,
                        help="sandbox-exec wrapper for haider")
    parser.add_argument("--original", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    original_before = digest(args.original)
    adapter_copy = args.output / "adapters/haider-agent/adapter.toml"
    adapter_copy.parent.mkdir(parents=True, exist_ok=True)
    adapter_copy.write_bytes(ADAPTER.read_bytes())
    rounds, peaks = [], []
    for index in range(args.rounds):
        path = args.output / f"round-{index}.json"
        # A failed rerun must not inherit the previous run's result.
        path.unlink(missing_ok=True)
        argv = [sys.executable, "-m", "bench.conformance", "--adapter", str(adapter_copy),
                "--executable", str(args.executable), "--model", "deepseek-v4-flash",
                "--context-window", "131072", "--max-output-tokens", "8192",
                "--max-turns", "20", "--process-timeout", "15", "--proxy-timeout", "20",
                "--round-index", str(index), "--json-report", str(path)]
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("HAIDER_") and not key.endswith(("_API_KEY", "_TOKEN", "_SECRET"))}
        env.update(PYTHONPATH=str(BENCH), PYTHONDONTWRITEBYTECODE="1", TMPDIR="/tmp")
        load_start = os.getloadavg()[0]
        slots_start = slot_state()
        done = subprocess.run(argv, cwd=BENCH, env=env, text=True, capture_output=True)
        (args.output / f"round-{index}.stdout").write_text(done.stdout)
        (args.output / f"round-{index}.stderr").write_text(done.stderr)
        round_row = {"round": index, "argv": argv, "sandbox_executable": str(args.executable),
                     "exit_code": done.returncode, "load_1m_start": load_start,
                     "slot_state_start": slots_start, "slot_state_end": slot_state(),
                     "load_1m_end": os.getloadavg()[0], "report_path": str(path)}
        round_row.update(round_result(path))
        rounds.append(round_row)
        (args.output / "runs.json").write_text(json.dumps(rounds, indent=2) + "\n")
        case = round_row["large_reply"]
        evidence = case.get("evidence")
        peak = evidence.get("peak_rss_bytes") if isinstance(evidence, dict) else None
        if type(peak) is int and peak > 0:
            peaks.append(peak)
            print(f"round={index} exit={done.returncode} {LARGE}={case.get('status')} peak={peak}", flush=True)
        else:
            print(f"round={index} exit={done.returncode} {case.get('reason', 'invalid peak')}", flush=True)
    original_after = digest(args.original)
    complete = len(peaks) == args.rounds and all(
        row.get("no_tool", {}).keys() == NO_TOOL and row.get("overall") is not None
        and all(status not in (None, "MISSING") for status in row["status_set"].values())
        for row in rounds
    )
    report = {"schema": "rss-census-conformance-v1", "original_binary": str(args.original),
              "original_sha256_before": original_before, "original_sha256_after": original_after,
              "hashes_unchanged": original_before == original_after,
              "adapter_source_sha256": digest(ADAPTER), "adapter_copy_sha256": digest(adapter_copy),
              "peak_source": "wait4_high_water_reaped_launch_tree",
              "large_reply_peak_bytes": median_mad(peaks) if peaks and complete else None,
              "expected_rounds": args.rounds, "rounds": rounds}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if not report["hashes_unchanged"] or not complete:
        raise RuntimeError("conformance output incomplete or binary changed")


if __name__ == "__main__":
    main()
