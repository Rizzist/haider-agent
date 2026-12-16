#!/usr/bin/env python3
"""Print all four A/B arms, retaining independent measurements."""

from __future__ import annotations

import argparse
from pathlib import Path

from measurements import (ARMS, Group, OFFSETS, arm_groups, matrix_summary, number,
                          snapshot_cpu_ms as cpu_ms)


def fmt(values, unit, divisor=1):
    return Group(values).format(unit, 3, divisor)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    summary = matrix_summary(args.root)
    print("All CPU/wall cells below are noisy — not for acceptance.")
    print("\n| Arm | Row / offset | RSS peak MiB | RSS settled MiB | Footprint MiB | CPU ms | Wall ms |")
    print("|---|---|---|---|---|---|---|")
    for arm in ARMS:
        warm, widths = arm_groups(args.root, arm, summary)

        def emit(label, peak, snaps, cpu, wall, unit="ms"):
            values = [peak.format("MiB", 3, 1 << 20)]
            for key in ("rss_bytes", "footprint_bytes"):
                values.append(snaps.map(lambda s: number(s, "rusage_v6", key)).format("MiB", 3, 1 << 20))
            print("| " + " | ".join([arm, label, *values, cpu.format(unit, 3), wall.format("ms", 3)]) + " |")

        for offset, row in OFFSETS.items():
            peak = (warm.turns.map(lambda ts: max(number(t, "daemon_peak_rss_kib") for t in ts) * 1024)
                    if offset == "0" else Group([], "no peak sampled"))
            coverage = "daemon + reaped children" if warm.has_children[offset] == {True} else "daemon only"
            emit(f"{row} +{offset}s", peak, warm.snapshots[offset], *warm.timing(offset),
                 ("ms CLI tree + " if offset == "0" else "ms ") + coverage)
        for width, runs in widths.items():
            emit(f"R8 width {width}", runs.map(lambda r: number(r, "peak_rss_bytes")),
                 runs.map(lambda r: r.get("post_close")), runs.map(lambda r: number(r, "turn_cpu_ms")),
                 runs.map(lambda r: number(r, "turn_wall_ns") / 1e6))


if __name__ == "__main__":
    main()
