#!/usr/bin/env python3
"""Print all four A/B arms, retaining independent measurements."""

from __future__ import annotations

import argparse
from pathlib import Path

from measurements import OFFSETS, width_cpu, width_wall
from report_table import memory_value
from run_seal import load_output


def rows(arm, warm, widths, memory):
    cells = {c["id"]: c for c in memory.cells}
    result = []
    def emit(label, peak, settled, cpu, wall, unit="ms"):
        def get(prefix, metric):
            return memory_value(f"{prefix}-{metric}_bytes", cells, memory.unavailable, digits=3)
        values = [get(peak, "rss_peak") if peak else "unavailable — no peak sampled",
                  get(settled, "rss_settled"), get(settled, "footprint")]
        result.append([arm, label, *values, cpu.format(unit, 3), wall.format("ms", 3)])

    for offset, row in OFFSETS.items():
        peak = f"R4-{arm}-daemon" if offset == "0" else None
        coverage = "daemon + reaped children" if warm.has_children[offset] == {True} else "daemon only"
        emit(f"{row} +{offset}s", peak, f"{row}-{arm}-daemon-{offset}s", *warm.timing(offset),
             ("ms CLI tree + " if offset == "0" else "ms ") + coverage)
    for width, runs in widths.items():
        prefix = f"R8-{arm}-daemon-w{width}"
        emit(f"R8 width {width}", prefix, prefix + "-post-close", runs.map(width_cpu), runs.map(width_wall))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    document = load_output(parser.parse_args().cells, "ab")
    print("All CPU/wall cells below are noisy — not for acceptance.")
    print("\n| Arm | Row / offset | RSS peak MiB | RSS settled MiB | Footprint MiB | CPU ms | Wall ms |")
    print("|---|---|---|---|---|---|---|")
    for row in document["rows"]:
        print("| " + " | ".join(row) + " |")


if __name__ == "__main__":
    main()
