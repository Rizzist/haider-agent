#!/usr/bin/env python3
"""Print a conservative R1–R11 main table from reconciled cells."""

from __future__ import annotations

import argparse
from functools import cache
import json
import math
from pathlib import Path
import statistics

from time_units import time_ms, time_record

MIB = 1 << 20


def read_json(path: Path) -> object:
    """Treat an unreadable optional input as missing data for this row only."""
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def records(path: Path, key: str) -> list[dict]:
    document = read_json(path)
    rows = document.get(key) if isinstance(document, dict) else None
    if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
        return []
    return rows


def sum_known(values: list[float | None]) -> float | None:
    return sum(values) if all(value is not None for value in values) else None


def snapshot_cpu_ms(snapshot: dict, legacy_timebase: dict | None = None) -> float | None:
    usage = snapshot["rusage_v6"]
    if usage.get("time_fields", {}) == {} and isinstance(legacy_timebase, dict):
        # The explicit legacy option and the saved source-host timebase are
        # provenance for old helper output, never for the R10 collector.
        usage = {**usage, "time_fields": {
            key: time_record("mach_ticks", "legacy proc_pid_rusage(RUSAGE_INFO_V6)",
                             **legacy_timebase)
            for key in ("user_cpu_ns", "system_cpu_ns")
        }}
    values = [time_ms(usage, key) for key in ("user_cpu_ns", "system_cpu_ns")]
    return sum_known(values)


def replay_wall_ms(summary: dict) -> list[float | None]:
    result = []
    for sample in summary["samples"]:
        path = sample.get("rss_census_samples_path")
        stream = read_json(Path(path)) if isinstance(path, str) else None
        if not isinstance(stream, list) or not stream:
            result.append(None)
            continue
        result.append(difference(time_ms(stream[-1], "monotonic_ns"),
                                 time_ms(stream[0], "monotonic_ns")))
    return result


def difference(end: float | None, start: float | None) -> float | None:
    return end - start if end is not None and start is not None else None


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    parser.add_argument("--legacy-helper-ticks", action="store_true",
                        help="interpret old helper CPU using its saved source-host timebase")
    args = parser.parse_args()
    document = json.loads(args.cells.read_text())
    cells = {cell["id"]: cell for cell in document["cells"]}
    raw = args.cells.parent

    @cache
    def saved_timebase() -> dict:
        data = read_json(raw / "helper-timebase-correction.json")
        if not isinstance(data, dict):
            return {}
        return {key: data.get(key) for key in ("mach_timebase_numer", "mach_timebase_denom")}

    def helper_cpu(snapshot: dict) -> float | None:
        return snapshot_cpu_ms(snapshot, saved_timebase() if args.legacy_helper_ticks else None)

    def tui_ms(sample: dict, key: str) -> float | None:
        if not isinstance(sample, dict):
            return None
        if "time_fields" not in sample:
            # The old live TUI sampler used time.monotonic_ns and stored raw
            # proc_pid_rusage ticks under either CPU key. Only that format
            # can borrow the saved source-host ratio.
            if key == "monotonic_ns":
                record = time_record("nanoseconds", "legacy time.monotonic_ns")
            else:
                record = time_record("mach_ticks", "legacy proc_pid_rusage", **saved_timebase())
            sample = {**sample, "time_fields": {key: record}}
        return time_ms(sample, key)

    def timing(values: list[float | None], unit: str) -> str:
        if not values or any(type(value) not in (int, float) or not math.isfinite(value)
                             for value in values):
            return f"unit unknown (n={len(values)})"
        median = statistics.median(values)
        mad = statistics.median(abs(value - median) for value in values)
        return f"{median:.2f} ± {mad:.2f} {unit} (n={len(values)}; noisy — not for acceptance)"

    def value(key: str, suffix: str = "") -> str:
        cell = cells.get(key)
        if cell is None:
            return "UNMEASURED (n=0)"
        authority = " wait4" if cell.get("peak_source") == "wait4_high_water" else " sampled" if cell.get("metric") == "rss_peak_bytes" else ""
        return (f"{cell['total_bytes']/MIB:.2f} ± {cell['spread_bytes']/MIB:.2f} MiB"
                f" (n={cell['n']}{authority}){suffix}")

    def live_tui_timing(version: str, row: str) -> tuple[str, str] | None:
        path = raw / f"{row.lower()}-{version}-n5/report.json"
        paired = raw / f"{row.lower()}-{version}-paired-n5/report.json"
        full_timing_pair = raw / f"{row.lower()}-{version}-paired-v2-n5/report.json"
        if full_timing_pair.exists():
            paired = full_timing_pair
        if paired.exists():
            runs = records(paired, "rows")
            paired_times = [run.get("workload_timing") for run in runs]
            if paired_times and all(
                isinstance(t, dict) and "product_cpu_ms" in t and "wall_ms" in t
                for t in paired_times
            ):
                return (timing([t["product_cpu_ms"] for t in paired_times],
                               "ms turn CLIs/reaped children + TUI/daemon through settle"),
                        timing([t["wall_ms"] for t in paired_times],
                               "ms first turn through TUI settle"))
        if not path.exists() and not paired.exists():
            return None
        cpu, wall = [], []
        for run in records(path, "rows"):
            tui = run.get("tui")
            samples = tui.get("samples") if isinstance(tui, dict) else None
            if not isinstance(samples, list) or not samples or not isinstance(samples[-1], dict):
                cpu.append(None)
                wall.append(None)
                continue
            last = samples[-1]
            key = "cpu_mach_ticks" if "cpu_mach_ticks" in last else "cpu_ns"
            cpu.append(tui_ms(last, key))
            wall.append(difference(tui_ms(last, "monotonic_ns"),
                                   tui_ms(samples[0], "monotonic_ns")))
        return (timing(cpu, "ms TUI-only through settle"),
                timing(wall, "ms TUI paint+2s settle"))

    print("| Row | Contender | RSS peak | RSS settled | Physical footprint | CPU | Wall |")
    print("|---|---|---|---|---|---|---|")
    for row in [f"R{index}" for index in range(1, 12)]:
        for version in ("971", "972", "973"):
            peak = settled = footprint = "UNMEASURED (n=0)"
            cpu = wall = "UNMEASURED; noisy — not for acceptance"
            if row == "R1":
                peak = value(f"R1-{version}-daemon-rss_peak_bytes")
                settled = value(f"R1-{version}-daemon-10s-rss_settled_bytes")
                footprint = value(f"R1-{version}-daemon-10s-footprint_bytes")
                path = raw / f"r1-{version}-n5/report.json"
                if path.exists():
                    runs = records(path, "runs")
                    cpu = timing([helper_cpu(run["snapshots"]["10s"])
                                  for run in runs], "ms daemon lifetime at +10s")
                    wall = timing([difference(time_ms(run["samples"][-1], "monotonic_ns"),
                                              time_ms(run["samples"][0], "monotonic_ns"))
                                   for run in runs], "ms idle sampling window")
            elif row == "R2":
                peak = value(f"R2-{version}-combined-rss_peak_bytes", " simultaneous client+daemon")
                path = raw / f"r2-{version}.json"
                if path.exists():
                    runs = records(path, "samples")
                    cpu = timing([sample["process_tree_cpu_ms"] for sample in runs], "ms")
                    wall = timing([sample["wall_ms"] for sample in runs], "ms")
            elif row == "R3":
                peak = value(f"R3-{version}-client-rss_peak_bytes", " reaped launch tree; owner unresolved")
                path = raw / f"conformance-{version}-good/report.json"
                if path.exists():
                    rounds = records(path, "rounds")
                    cpu = timing([r["large_reply"]["evidence"]["cpu_total_ms"] for r in rounds], "ms")
                    wall = timing([r["large_reply"]["evidence"]["harness_wall_ms"] for r in rounds], "ms")
            elif row == "R4":
                peak = value(f"R4-{version}-daemon-rss_peak_bytes")
                if f"R4-{version}-combined-rss_peak_bytes" in cells:
                    peak += "; client: " + value(f"R4-{version}-client-rss_peak_bytes")
                    peak += "; combined: " + value(f"R4-{version}-combined-rss_peak_bytes")
                settled = value(f"R4-{version}-daemon-0s-rss_settled_bytes")
                footprint = value(f"R4-{version}-daemon-0s-footprint_bytes")
                path = raw / f"warm-{version}-n5/report.json"
                if path.exists():
                    runs = records(path, "rows")
                    wall = timing([run["burst_duration_s"] * 1000 for run in runs],
                                  "ms burst")
                    cpu = timing([sum_known([helper_cpu(run["snapshots"]["0"]),
                                            sum(turn["client_cpu_ms"] for turn in run["turns"])])
                                  for run in runs], "ms CLI/reaped children + daemon lifetime")
            elif row in {"R5", "R6", "R7"}:
                offset = {"R5": "5", "R6": "15", "R7": "60"}[row]
                settled = value(f"{row}-{version}-daemon-{offset}s-rss_settled_bytes")
                footprint = value(f"{row}-{version}-daemon-{offset}s-footprint_bytes")
                path = raw / f"warm-{version}-n5/report.json"
                if path.exists():
                    runs = records(path, "rows")
                    cpu = timing([difference(helper_cpu(run["snapshots"][offset]),
                                             helper_cpu(run["snapshots"]["0"]))
                                  for run in runs], "ms daemon idle interval")
                    wall = timing([difference(time_ms(run["snapshots"][offset]["rusage_v6"], "capture_wall_ns"),
                                              time_ms(run["snapshots"]["0"]["rusage_v6"], "capture_wall_ns"))
                                   for run in runs], "ms idle interval")
            elif row == "R8":
                peak = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-rss_peak_bytes')}"
                                 for w in (1, 2, 4, 8))
                settled = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-post-close-rss_settled_bytes')}"
                                    for w in (1, 2, 4, 8))
                footprint = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-post-close-footprint_bytes')}"
                                      for w in (1, 2, 4, 8))
                path = raw / f"r8-{version}-n5/report.json"
                if path.exists():
                    runs = records(path, "runs")
                    if all("turn_cpu_ms" in run for run in runs):
                        cpu = "; ".join(
                            f"w{w}: {timing([run['turn_cpu_ms'] for run in runs if run['width'] == w], 'ms process+reaped children')}"
                            for w in (1, 2, 4, 8))
                    wall = "; ".join(
                        f"w{w}: {timing([run['turn_wall_ns']/1e6 for run in runs if run['width'] == w], 'ms turns')}"
                        for w in (1, 2, 4, 8))
            elif row == "R9":
                peak = value(f"R9-{version}-tui-live-rss_peak_bytes")
                settled = value(f"R9-{version}-tui-live-rss_settled_bytes")
                footprint = value(f"R9-{version}-tui-live-footprint_bytes")
                tui_timing = live_tui_timing(version, row)
                if tui_timing:
                    cpu, wall = tui_timing
                if f"R9-{version}-tui-daemon-combined-rss_peak_bytes" in cells:
                    peak += "; combined: " + value(f"R9-{version}-tui-daemon-combined-rss_peak_bytes")
                    settled += "; combined: " + value(f"R9-{version}-tui-daemon-combined-rss_settled_bytes")
                    footprint += "; combined: " + value(f"R9-{version}-tui-daemon-combined-footprint_bytes")
            elif row == "R10":
                peak = "; ".join(f"{n} rows: {value(f'R10-{version}-tui-{n}-rows-rss_peak_bytes')}"
                                 for n in (1000, 50000))
                settled = "; ".join(f"{n} rows: {value(f'R10-{version}-tui-{n}-rows-rss_settled_bytes')}"
                                    for n in (1000, 50000))
                footprint = "; ".join(f"{n} rows: {value(f'R10-{version}-tui-{n}-rows-footprint_bytes')}"
                                      for n in (1000, 50000))
                paths = {n: raw / f"tui-{version}-{n}/summary.json" for n in (1000, 50000)}
                if all(path.exists() for path in paths.values()):
                    summaries = {n: {"samples": records(path, "samples")} for n, path in paths.items()}
                    cpu = "; ".join(
                        f"{n} rows: {timing([time_ms(sample, 'cpu_total_us') for sample in summaries[n]['samples']], 'ms TUI process')}"
                        for n in (1000, 50000))
                    wall = "; ".join(
                        f"{n} rows: {timing(replay_wall_ms(summaries[n]), 'ms replay sampling window')}"
                        for n in (1000, 50000))
            elif row == "R11":
                peak = value(f"R11-{version}-tui-image-rss_peak_bytes")
                settled = value(f"R11-{version}-tui-image-rss_settled_bytes")
                footprint = value(f"R11-{version}-tui-image-footprint_bytes")
                tui_timing = live_tui_timing(version, row)
                if tui_timing:
                    cpu, wall = tui_timing
                if f"R11-{version}-tui-daemon-combined-rss_peak_bytes" in cells:
                    peak += "; combined: " + value(f"R11-{version}-tui-daemon-combined-rss_peak_bytes")
                    settled += "; combined: " + value(f"R11-{version}-tui-daemon-combined-rss_settled_bytes")
                    footprint += "; combined: " + value(f"R11-{version}-tui-daemon-combined-footprint_bytes")
            print(f"| {row} | {version} | {peak} | {settled} | {footprint} | {cpu} | {wall} |")


if __name__ == "__main__":
    main()
