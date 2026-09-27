#!/usr/bin/env python3
"""Run the feature-only prompt cap × idle eviction R4–R8 matrix."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import statistics
import subprocess
import sys

HERE = Path(__file__).resolve().parent
from measure import write_wrappers  # noqa: E402


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values), "n": len(values)}


def run_or_resume(argv: list[str], report: Path, log: Path, binary_sha: str,
                  repeats: int, *, warm: bool) -> dict:
    if report.exists():
        old = json.loads(report.read_text())
        actual = len(old["rows"] if warm else old["runs"])
        if old.get("hashes_unchanged") and old.get("sha256_after") == binary_sha and actual == (
                repeats if warm else repeats * 4):
            return {"argv": argv, "exit_code": 0, "reused_valid_report": True,
                    "report": str(report), "log": str(log)}
    completed = subprocess.run(argv, text=True, capture_output=True)
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_text(completed.stdout + "\n--- stderr ---\n" + completed.stderr)
    record = {"argv": argv, "exit_code": completed.returncode,
              "reused_valid_report": False, "report": str(report), "log": str(log)}
    if completed.returncode:
        raise RuntimeError(f"matrix command failed {completed.returncode}: {argv}; see {log}")
    return record


def summarize(warm: dict, r8: dict) -> dict:
    burst = median_mad([max(int(turn["daemon_peak_rss_kib"]) for turn in row["turns"]) * 1024
                        for row in warm["rows"]])
    durations = [float(row["burst_duration_s"]) for row in warm["rows"]]
    median_duration = statistics.median(durations)
    width = {str(n): median_mad([int(row["peak_rss_bytes"]) for row in r8["runs"]
                                 if row["width"] == n]) for n in (1, 2, 4, 8)}
    return {"warm_burst_peak_rss_bytes": burst, "warm_rss_by_offset": warm["rss_by_offset"],
            "burst_duration_seconds": {
                "n": len(durations), "median": median_duration,
                "mad": statistics.median(abs(value - median_duration) for value in durations),
                "min": min(durations), "max": max(durations),
                "at_or_above_5s_count": sum(value >= 5 for value in durations),
                "idle_timer_seconds": 5},
            "r8_width_peak_rss_bytes": width,
            "r8_marginal_bytes_per_session": {
                "2_to_4": (width["4"]["median"] - width["2"]["median"]) // 2,
                "4_to_8": (width["8"]["median"] - width["4"]["median"]) // 4},
            "timing_grade": "noisy — not for acceptance unless a separate quiet admission is recorded"}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary-dir", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    if args.repeats < 5:
        parser.error("the A/B census requires at least five repeats per cell")
    args.binary_dir = args.binary_dir.resolve()
    args.helper = args.helper.resolve()
    args.scratch = args.scratch.resolve()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    sha_before = digest(args.binary_dir / "haiderd")
    summary = {"schema": "rss-census-ab-matrix-v1", "feature_build_haiderd_sha256": sha_before,
               "repeats_per_arm": args.repeats, "arms": {}}
    for cap in (16, 8):
        for idle_evict in (0, 1):
            label = f"cap{cap}-{'evict' if idle_evict else 'retain'}"
            arm_dir = args.output / label
            arm_dir.mkdir(parents=True, exist_ok=True)
            toggles = {"HAIDER_RSS_CENSUS_PROMPT_CAP": str(cap),
                       "HAIDER_RSS_CENSUS_IDLE_EVICT": str(idle_evict)}
            wrappers = write_wrappers(args.scratch / label / "wrappers", args.binary_dir,
                                      {**toggles, "HAIDER_RUN_DAEMON_IDLE_TTL_MS": "180000"})
            warm_output = arm_dir / "warm"
            warm_argv = [sys.executable, str(HERE / "warm_settle.py"),
                         "--bin-dir", str(args.scratch / label / "wrappers"),
                         "--daemon-binary", str(args.binary_dir / "haiderd"),
                         "--helper", str(args.helper), "--output", str(warm_output),
                         "--repeats", str(args.repeats)]
            warm_run = run_or_resume(warm_argv, warm_output / "report.json",
                                     arm_dir / "warm.log", sha_before, args.repeats, warm=True)
            r8_output = arm_dir / "r8"
            r8_argv = [sys.executable, str(HERE / "r8_driver.py"),
                       "--binary", str(args.binary_dir / "haiderd"),
                       "--helper", str(args.helper), "--output", str(r8_output),
                       "--repeats", str(args.repeats),
                       "--width", "1", "--width", "2", "--width", "4", "--width", "8"]
            for key, value in toggles.items():
                r8_argv.extend(("--toggle", key, value))
            r8_run = run_or_resume(r8_argv, r8_output / "report.json",
                                   arm_dir / "r8.log", sha_before, args.repeats, warm=False)
            warm = json.loads((warm_output / "report.json").read_text())
            r8 = json.loads((r8_output / "report.json").read_text())
            summary["arms"][label] = {"toggles": toggles, "wrappers": wrappers,
                                       "commands": [warm_run, r8_run],
                                       "measurements": summarize(warm, r8)}
            (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
            print(f"completed A/B arm {label}", flush=True)
    sha_after = digest(args.binary_dir / "haiderd")
    summary["feature_build_haiderd_sha256_after"] = sha_after
    summary["hashes_unchanged"] = sha_before == sha_after
    (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    if sha_before != sha_after:
        raise RuntimeError("instrumented haiderd binary hash changed during the A/B matrix")


if __name__ == "__main__":
    main()
