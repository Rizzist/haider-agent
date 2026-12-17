#!/usr/bin/env python3
"""Print all R1–R11 measurements, including reasons for unavailable values."""

from __future__ import annotations

import argparse
from pathlib import Path

from measurements import (OFFSETS, SIZES, VERSIONS, WIDTHS, elapsed, field, number, replay_cpu,
                          sequence, snapshot_cpu_ms, width_cpu, width_wall)
from fractions import Fraction
from time_units import fixed
from run_seal import load_output, MISMATCH

MIB = 1 << 20


def timing(data, row):
    if row == "R1":
        def cpu(run):
            snap = field(run, "snapshots", "10s")
            for key in ("user_cpu_ns", "system_cpu_ns"):
                number(snap, "rusage_v6", key)
            return snapshot_cpu_ms(snap)
        return (data.idle.map(cpu).format("ms daemon lifetime at +10s"),
                data.idle.map(lambda r: elapsed(sequence(r, "samples"))).format("ms idle sampling window"))
    if row == "R2":
        return (data.small.map(lambda r: number(r, "process_tree_cpu_ms")).format("ms"),
                data.small.map(lambda r: number(r, "wall_ms")).format("ms"))
    if row == "R3":
        return (data.large.map(lambda r: number(r, "cpu_total_ms")).format("ms"),
                data.large.map(lambda r: number(r, "harness_wall_ms")).format("ms"))
    if row in OFFSETS.values():
        offset = {"R4": "0", "R5": "5", "R6": "15", "R7": "60"}[row]
        cpu, wall = data.warm.timing(offset)
        coverage = "daemon + reaped children" if data.warm.has_children[offset] == {True} else "daemon only"
        return (cpu.format(("ms CLI tree + " if row == "R4" else "ms idle interval, ") + coverage),
                wall.format("ms burst" if row == "R4" else "ms idle interval"))
    if row == "R8":
        def widths(read, unit):
            return "; ".join(f"w{w}: {group.map(read).format(unit)}" for w, group in data.widths.items())
        return (widths(width_cpu, "ms process+reaped children"),
                widths(width_wall, "ms turns"))
    if row == "R10":
        return ("; ".join(f"{n} rows: " + data.replays[n].map(
                    replay_cpu).format("ms TUI process") for n in SIZES),
                "; ".join(f"{n} rows: " + data.streams[n].map(
                    elapsed).format("ms replay sampling window") for n in SIZES))
    return data.live_timing(row)


def memory_value(key, cells, unavailable, digits=2, suffix=""):
    cell = cells.get(key)
    if cell is None:
        reason = unavailable.get(key, "missing measurement")
        return ("unavailable: " if reason == MISMATCH else "unavailable — ") + reason
    mid, mad = [fixed(Fraction(cell[k], MIB), digits) for k in ("total_bytes", "spread_bytes")]
    source = ""
    if digits == 2 and cell["metric"] == "rss_peak_bytes":
        source = " wait4" if cell.get("peak_source") == "wait4_high_water" else " sampled"
    return f"{mid} ± {mad} MiB (n={cell['n']}{source}){suffix}"


def memory(row, version, cells, unavailable):
    def value(name, metric, suffix=""):
        key = f"{row}-{version}-{name}-{metric}_bytes"
        return memory_value(key, cells, unavailable, suffix=suffix)

    def triple(name, settled=None):
        return [value(name, "rss_peak"), value(settled or name, "rss_settled"),
                value(settled or name, "footprint")]

    if row in ("R8", "R10"):
        groups = ([(f"w{w}", triple(f"daemon-w{w}", f"daemon-w{w}-post-close")) for w in WIDTHS]
                  if row == "R8" else [(f"{n} rows", triple(f"tui-{n}-rows")) for n in SIZES])
        return ["; ".join(f"{label}: {parts[i]}" for label, parts in groups) for i in range(3)]
    if row in ("R9", "R11"):
        parts = triple("tui-live" if row == "R9" else "tui-image")
        parts = [a + "; combined: " + b for a, b in zip(parts, triple("tui-daemon-combined"))]
        return parts
    if row in ("R2", "R3"):
        peak = (value("combined", "rss_peak", " simultaneous client+daemon") if row == "R2" else
                value("client", "rss_peak", " reaped launch tree, owner unresolved"))
        return [peak, "unavailable — no settle", "unavailable — no footprint"]
    offset = {"R1": 10, "R4": 0, "R5": 5, "R6": 15, "R7": 60}[row]
    parts = triple("daemon", f"daemon-{offset}s")
    if row == "R4":
        for name in ("client", "combined"):
            parts[0] += f"; {name}: " + value(name, "rss_peak")
    return parts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    document = load_output(parser.parse_args().cells, "main")
    cells = {c["id"]: c for c in document["cells"]}
    print("| Row | Contender | RSS peak | RSS settled | Physical footprint | CPU (noisy, not for acceptance) | Wall (noisy, not for acceptance) |")
    print("|---|---|---|---|---|---|---|")
    for index in range(1, 12):
        row = f"R{index}"
        for version in VERSIONS:
            parts = memory(row, version, cells, document["unavailable"])
            print("| " + " | ".join([row, version, *parts, *document["timing"][version][row]]) + " |")


if __name__ == "__main__":
    main()
