#!/usr/bin/env python3
"""Print all four A/B arms from the completed, hash-checked raw matrix."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics

from report_table import difference, snapshot_cpu_ms as cpu_ms, sum_known
from time_units import time_ms


def fmt(values: list[float | None], unit: str, divisor: float = 1) -> str:
    if not values or any(value is None for value in values):
        return f"unit unknown (n={len(values)})"
    values = [value / divisor for value in values]
    median = statistics.median(values)
    mad = statistics.median(abs(value - median) for value in values)
    return f"{median:.3f} ± {mad:.3f} {unit} (n={len(values)})"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    summary = json.loads((args.root / "summary.json").read_text())
    if not summary.get("hashes_unchanged") or len(summary["arms"]) != 4:
        raise ValueError("A/B matrix is incomplete or its binary identity changed")
    print("All CPU/wall cells below are noisy — not for acceptance; no quiet admission is implied.")
    print("\n| Arm | Row / offset | RSS peak MiB | RSS settled MiB | Footprint MiB | CPU ms | Wall ms |")
    print("|---|---|---|---|---|---|---|")
    for arm in summary["arms"]:
        warm = json.loads((args.root / arm / "warm/report.json").read_text())["rows"]
        for offset in ("0", "4.5", "5", "6", "15", "60"):
            row = {"0": "R4", "4.5": "R5", "5": "R5", "6": "R5", "15": "R6", "60": "R7"}[offset]
            snapshots = [run["snapshots"][offset] for run in warm]
            peak = fmt([max(turn["daemon_peak_rss_kib"] for turn in run["turns"]) * 1024
                        for run in warm], "MiB", 1 << 20) if offset == "0" else "UNMEASURED"
            cpu = [sum_known([sum(turn["client_cpu_ms"] for turn in run["turns"]), cpu_ms(snap)])
                   if offset == "0" else difference(cpu_ms(snap), cpu_ms(run["snapshots"]["0"]))
                   for run, snap in zip(warm, snapshots)]
            wall = [run["burst_duration_s"] * 1000 if offset == "0" else
                    difference(time_ms(snap["rusage_v6"], "capture_wall_ns"),
                               time_ms(run["snapshots"]["0"]["rusage_v6"], "capture_wall_ns"))
                    for run, snap in zip(warm, snapshots)]
            rss = fmt([snap["rusage_v6"]["rss_bytes"] for snap in snapshots], "MiB", 1 << 20)
            footprint = fmt([snap["rusage_v6"]["footprint_bytes"] for snap in snapshots], "MiB", 1 << 20)
            print(f"| {arm} | {row} +{offset}s | {peak} | {rss} | {footprint} | {fmt(cpu, 'ms')} | {fmt(wall, 'ms')} |")
        runs = json.loads((args.root / arm / "r8/report.json").read_text())["runs"]
        for width in (1, 2, 4, 8):
            selected = [run for run in runs if run["width"] == width]
            peak = fmt([run["peak_rss_bytes"] for run in selected], "MiB", 1 << 20)
            settled = fmt([run["post_close"]["rusage_v6"]["rss_bytes"] for run in selected], "MiB", 1 << 20)
            footprint = fmt([run["post_close"]["rusage_v6"]["footprint_bytes"] for run in selected], "MiB", 1 << 20)
            cpu = fmt([run["turn_cpu_ms"] for run in selected], "ms")
            wall = fmt([run["turn_wall_ns"] / 1e6 for run in selected], "ms")
            print(f"| {arm} | R8 width {width} | {peak} | {settled} | {footprint} | {cpu} | {wall} |")


if __name__ == "__main__":
    main()
