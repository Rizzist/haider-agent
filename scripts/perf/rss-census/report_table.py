#!/usr/bin/env python3
"""Print all R1–R11 measurements, including reasons for unavailable values."""

from __future__ import annotations

import argparse
from pathlib import Path

from measurements import (
    Census, OFFSETS, SIZES, VERSIONS, WIDTHS, Unavailable, count, elapsed, field,
    number, read_json, replay_stream, sequence, snapshot_cpu_ms, time_ms,
)

MIB = 1 << 20


def replay_wall_ms(summary):
    def wall(sample):
        try:
            return elapsed(replay_stream(sample))
        except Unavailable:
            return None
    return list(map(wall, summary["samples"]))


def timing(data, row):
    if row == "R1":
        def cpu(run):
            snap = field(run, "snapshots", "10s")
            for key in ("user_cpu_ns", "system_cpu_ns"):
                number(snap, "rusage_v6", key)
            return snapshot_cpu_ms(snap, data.legacy)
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
        return (widths(lambda r: number(r, "turn_cpu_ms"), "ms process+reaped children"),
                widths(lambda r: number(r, "turn_wall_ns") / 1e6, "ms turns"))
    if row == "R10":
        return ("; ".join(f"{n} rows: " + data.replays[n].map(
                    lambda s: time_ms(s, "cpu_total_us")).format("ms TUI process") for n in SIZES),
                "; ".join(f"{n} rows: " + data.streams[n].map(
                    elapsed).format("ms replay sampling window") for n in SIZES))
    return data.live_timing(row)


def memory(row, data, cells, unavailable):
    version = data.version
    def value(name, metric, suffix=""):
        key = f"{row}-{version}-{name}-{metric}_bytes"
        cell = cells.get(key)
        if cell is None:
            return "unavailable — " + str(unavailable.get(key, "missing measurement"))
        if data.strict or "binary_sha256" in cell:
            expected = data.tui if row in ("R9", "R10", "R11") else data.client if name == "client" else data.daemon
            if not expected or cell.get("binary_sha256") != expected:
                return "unavailable — cell build hash mismatch"
        try:
            total = number(cell, "total_bytes")
            spread = number(cell, "spread_bytes")
            n = count(field(cell, "n"), "n")
        except Unavailable as error:
            return f"unavailable — {error}"
        source = ""
        if metric == "rss_peak":
            source = " wait4" if cell.get("peak_source") == "wait4_high_water" else " sampled"
        return f"{total/MIB:.2f} ± {spread/MIB:.2f} MiB (n={n}{source}){suffix}"

    def triple(name, settled=None):
        return [value(name, "rss_peak"), value(settled or name, "rss_settled"),
                value(settled or name, "footprint")]

    if row in ("R8", "R10"):
        groups = ([(f"w{w}", triple(f"daemon-w{w}", f"daemon-w{w}-post-close")) for w in WIDTHS]
                  if row == "R8" else [(f"{n} rows", triple(f"tui-{n}-rows")) for n in SIZES])
        return ["; ".join(f"{label}: {parts[i]}" for label, parts in groups) for i in range(3)]
    if row in ("R9", "R11"):
        parts = triple("tui-live" if row == "R9" else "tui-image")
        if f"{row}-{version}-tui-daemon-combined-rss_peak_bytes" in cells:
            parts = [a + "; combined: " + b for a, b in zip(parts, triple("tui-daemon-combined"))]
        return parts
    if row in ("R2", "R3"):
        peak = (value("combined", "rss_peak", " simultaneous client+daemon") if row == "R2" else
                value("client", "rss_peak", " reaped launch tree, owner unresolved"))
        return [peak, "unavailable — no settle", "unavailable — no footprint"]
    offset = {"R1": 10, "R4": 0, "R5": 5, "R6": 15, "R7": 60}[row]
    parts = triple("daemon", f"daemon-{offset}s")
    if row == "R4" and f"R4-{version}-combined-rss_peak_bytes" in cells:
        for name in ("client", "combined"):
            parts[0] += f"; {name}: " + value(name, "rss_peak")
    return parts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    parser.add_argument("--legacy-helper-ticks", action="store_true",
                        help="use the saved timebase only for untagged historical helper data")
    args = parser.parse_args()
    document = read_json(args.cells)
    entries = document.get("cells") if isinstance(document, dict) else None
    if not isinstance(entries, list) or not all(
        isinstance(c, dict) and isinstance(c.get("id"), str) for c in entries
    ):
        parser.error("expected a cells list with string IDs")
    cells = {c["id"]: c for c in entries}
    unavailable = document.get("unavailable", {})
    if len(cells) != len(entries) or not isinstance(unavailable, dict):
        parser.error("duplicate cell or invalid availability map")
    inputs = {v: Census(args.cells.parent, v, args.legacy_helper_ticks, strict="schema" in document) for v in VERSIONS}
    print("| Row | Contender | RSS peak | RSS settled | Physical footprint | CPU (noisy, not for acceptance) | Wall (noisy, not for acceptance) |")
    print("|---|---|---|---|---|---|---|")
    for index in range(1, 12):
        row = f"R{index}"
        for version, data in inputs.items():
            parts = memory(row, data, cells, unavailable)
            print("| " + " | ".join([row, version, *parts, *timing(data, row)]) + " |")


if __name__ == "__main__":
    main()
