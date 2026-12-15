#!/usr/bin/env python3
"""Print a conservative R1–R11 main table from reconciled cells."""

from __future__ import annotations

import argparse
from collections import Counter
from collections.abc import Callable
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


class ObservationError(ValueError):
    """One incomplete measurement, independent of other metrics in the run."""


def field(record: dict, *keys: str) -> object:
    for index, key in enumerate(keys):
        if not isinstance(record, dict):
            name = keys[index - 1] if index else f"record for {key}"
            raise ObservationError(f"invalid {name}")
        if key not in record:
            raise ObservationError(f"missing {key}")
        record = record[key]
        if record is None:
            raise ObservationError(f"invalid {key}")
    return record


def sequence(run: dict, key: str) -> list:
    items = field(run, key)
    if not isinstance(items, list):
        raise ObservationError(f"invalid {key}")
    if not items:
        raise ObservationError(f"missing {key}")
    return items


def valid_number(value: object) -> bool:
    try:
        return type(value) in (int, float) and math.isfinite(value) and value >= 0
    except OverflowError:
        return False


def number(record: dict, *keys: str) -> float:
    value = field(record, *keys)
    if not valid_number(value):
        raise ObservationError(f"invalid {keys[-1]}")
    return value


def clock_ms(record: dict, key: str) -> float | None:
    number(record, key)
    return time_ms(record, key)


def idle_wall(run: dict) -> float | None:
    samples = sequence(run, "samples")
    if len(samples) < 2:
        raise ObservationError("missing clock endpoint")
    return difference(clock_ms(samples[-1], "monotonic_ns"), clock_ms(samples[0], "monotonic_ns"))


def reply_ms(run: dict, key: str) -> float:
    reply = field(run, "large_reply")
    if isinstance(reply, dict) and reply.get("status") == "MISSING":
        raise ObservationError("missing large_reply result")
    return number(reply, "evidence", key)


def sum_known(values: list[float | None]) -> float | None:
    return sum(values) if all(value is not None for value in values) else None


def snapshot_cpu_ms(snapshot: dict, legacy_timebase: dict | None = None) -> float | None:
    usage = snapshot.get("rusage_v6") if isinstance(snapshot, dict) else None
    if not isinstance(usage, dict):
        return None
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
    document = read_json(args.cells)
    entries = document.get("cells") if isinstance(document, dict) else None
    if not isinstance(entries, list) or not all(
        isinstance(cell, dict) and isinstance(cell.get("id"), str) for cell in entries
    ):
        parser.error("expected a cells list with string IDs")
    cells = {cell["id"]: cell for cell in entries}
    raw = args.cells.parent

    @cache
    def saved_timebase() -> dict:
        data = read_json(raw / "helper-timebase-correction.json")
        if not isinstance(data, dict):
            return {}
        return {key: data.get(key) for key in ("mach_timebase_numer", "mach_timebase_denom")}

    def helper_cpu(run: dict, offset: str) -> float | None:
        snapshot = field(run, "snapshots", offset)
        for key in ("user_cpu_ns", "system_cpu_ns"):
            number(snapshot, "rusage_v6", key)
        return snapshot_cpu_ms(snapshot, saved_timebase() if args.legacy_helper_ticks else None)

    def burst_cpu(run: dict) -> float | None:
        clients = sum(number(turn, "client_cpu_ms") for turn in sequence(run, "turns"))
        return sum_known([helper_cpu(run, "0"), clients])

    def capture_ms(run: dict, offset: str) -> float | None:
        usage = field(run, "snapshots", offset, "rusage_v6")
        if not isinstance(usage, dict):
            raise ObservationError("invalid rusage_v6")
        return clock_ms(usage, "capture_wall_ns")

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
        if not values or not all(valid_number(value) for value in values):
            return f"unit unknown (n={len(values)})"
        try:
            median = statistics.median(values)
            mad = statistics.median(abs(value - median) for value in values)
        except OverflowError:
            return f"invalid timing range (n={len(values)})"
        if not valid_number(median) or not valid_number(mad):
            return f"invalid timing range (n={len(values)})"
        return f"{median:.2f} ± {mad:.2f} {unit} (n={len(values)}; noisy — not for acceptance)"

    def metric(runs: list[dict], read: Callable, unit: str) -> str:
        # Keep the entire cohort. A median of just the intact observations
        # would silently change the sample size when a measurement is lost.
        try:
            values = [read(run) for run in runs]
            if any(v is not None and not valid_number(v) for v in values):
                raise ObservationError("invalid interval")
            return timing(values, unit)
        except ObservationError as error:
            return f"{error} (n={len(runs)})"
        except OverflowError:
            return f"invalid timing range (n={len(runs)})"

    def concurrent_timing(runs: list[dict]) -> tuple[str, str]:
        by_width = {width: [] for width in (1, 2, 4, 8)}
        unassigned = Counter()
        for run in runs:
            width = run.get("width")
            if type(width) is int and width in by_width:
                by_width[width].append(run)
            else:
                unassigned["invalid width" if "width" in run else "missing width"] += 1

        def widths(read: Callable, unit: str) -> str:
            parts = []
            for width, group in by_width.items():
                result = metric(group, read, unit) if group or not runs else "missing run (n=0)"
                parts.append(f"w{width}: {result}")
            # Never guess the width of an incomplete run or lose it silently.
            for reason, count in unassigned.items():
                parts.append(f"{reason} (n={count})")
            return "; ".join(parts)

        return (widths(lambda run: number(run, "turn_cpu_ms"), "ms process+reaped children"),
                widths(lambda run: number(run, "turn_wall_ns") / 1e6, "ms turns"))

    def value(key: str, suffix: str = "") -> str:
        cell = cells.get(key)
        if cell is None:
            return "UNMEASURED (n=0)"
        try:
            total = number(cell, "total_bytes")
            spread = number(cell, "spread_bytes")
            count = field(cell, "n")
            if type(count) is not int or count < 0:
                raise ObservationError("invalid n")
        except ObservationError as error:
            return str(error)
        authority = " wait4" if cell.get("peak_source") == "wait4_high_water" else " sampled" if cell.get("metric") == "rss_peak_bytes" else ""
        return (f"{total/MIB:.2f} ± {spread/MIB:.2f} MiB"
                f" (n={count}{authority}){suffix}")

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
                    cpu = metric(runs, lambda run: helper_cpu(run, "10s"), "ms daemon lifetime at +10s")
                    wall = metric(runs, idle_wall, "ms idle sampling window")
            elif row == "R2":
                peak = value(f"R2-{version}-combined-rss_peak_bytes", " simultaneous client+daemon")
                path = raw / f"r2-{version}.json"
                if path.exists():
                    runs = records(path, "samples")
                    cpu = metric(runs, lambda run: number(run, "process_tree_cpu_ms"), "ms")
                    wall = metric(runs, lambda run: number(run, "wall_ms"), "ms")
            elif row == "R3":
                peak = value(f"R3-{version}-client-rss_peak_bytes", " reaped launch tree; owner unresolved")
                path = raw / f"conformance-{version}-good/report.json"
                if path.exists():
                    rounds = records(path, "rounds")
                    cpu = metric(rounds, lambda run: reply_ms(run, "cpu_total_ms"), "ms")
                    wall = metric(rounds, lambda run: reply_ms(run, "harness_wall_ms"), "ms")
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
                    wall = metric(runs, lambda run: number(run, "burst_duration_s") * 1000, "ms burst")
                    cpu = metric(runs, burst_cpu, "ms CLI/reaped children + daemon lifetime")
            elif row in {"R5", "R6", "R7"}:
                offset = {"R5": "5", "R6": "15", "R7": "60"}[row]
                settled = value(f"{row}-{version}-daemon-{offset}s-rss_settled_bytes")
                footprint = value(f"{row}-{version}-daemon-{offset}s-footprint_bytes")
                path = raw / f"warm-{version}-n5/report.json"
                if path.exists():
                    runs = records(path, "rows")
                    cpu = metric(runs, lambda run: difference(helper_cpu(run, offset), helper_cpu(run, "0")),
                                 "ms daemon idle interval")
                    wall = metric(runs, lambda run: difference(capture_ms(run, offset), capture_ms(run, "0")),
                                  "ms idle interval")
            elif row == "R8":
                peak = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-rss_peak_bytes')}"
                                 for w in (1, 2, 4, 8))
                settled = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-post-close-rss_settled_bytes')}"
                                    for w in (1, 2, 4, 8))
                footprint = "; ".join(f"w{w}: {value(f'R8-{version}-daemon-w{w}-post-close-footprint_bytes')}"
                                      for w in (1, 2, 4, 8))
                path = raw / f"r8-{version}-n5/report.json"
                if path.exists():
                    cpu, wall = concurrent_timing(records(path, "runs"))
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
