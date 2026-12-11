#!/usr/bin/env python3
"""Print a conservative R1–R11 main table from reconciled cells."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics

from time_units import time_ms, time_record

MIB = 1 << 20


def sum_known(values: list[float | None]) -> float | None:
    return sum(values) if all(value is not None for value in values) else None


def snapshot_cpu_ms(snapshot: dict, legacy_timebase: dict | None = None) -> float | None:
    usage = snapshot["rusage_v6"]
    if not usage.get("time_fields") and legacy_timebase:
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
        stream = json.loads(Path(sample["rss_census_samples_path"]).read_text())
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
    timebase_path = raw / "helper-timebase-correction.json"
    timebase = json.loads(timebase_path.read_text()) if timebase_path.exists() else None
    legacy_timebase = {key: timebase.get(key) for key in ("mach_timebase_numer", "mach_timebase_denom")} if args.legacy_helper_ticks and timebase else None

    def timing(values: list[float | None], unit: str) -> str:
        if not values or any(value is None for value in values):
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
            paired_runs = json.loads(paired.read_text())["rows"]
            if all("workload_timing" in run for run in paired_runs):
                return (timing([run["workload_timing"]["product_cpu_ms"] for run in paired_runs],
                               "ms turn CLIs/reaped children + TUI/daemon through settle"),
                        timing([run["workload_timing"]["wall_ms"] for run in paired_runs],
                               "ms first turn through TUI settle"))
        if not path.exists() or not timebase:
            return None
        runs = json.loads(path.read_text())["rows"]
        clocks = [run["tui"]["samples"] for run in runs]
        cpu = timing([
            samples[-1].get("cpu_mach_ticks", samples[-1].get("cpu_ns"))
            * timebase["mach_timebase_numer"] / timebase["mach_timebase_denom"] / 1e6
            for samples in clocks], "ms TUI-only through settle")
        wall = timing([(samples[-1]["monotonic_ns"] - samples[0]["monotonic_ns"]) / 1e6
                       for samples in clocks], "ms TUI paint+2s settle")
        return cpu, wall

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
                    runs = json.loads(path.read_text())["runs"]
                    cpu = timing([snapshot_cpu_ms(run["snapshots"]["10s"], legacy_timebase)
                                  for run in runs], "ms daemon lifetime at +10s")
                    wall = timing([difference(time_ms(run["samples"][-1], "monotonic_ns"),
                                              time_ms(run["samples"][0], "monotonic_ns"))
                                   for run in runs], "ms idle sampling window")
            elif row == "R2":
                peak = value(f"R2-{version}-combined-rss_peak_bytes", " simultaneous client+daemon")
                path = raw / f"r2-{version}.json"
                if path.exists():
                    report = json.loads(path.read_text())
                    cpu = timing([sample["process_tree_cpu_ms"] for sample in report["samples"]], "ms")
                    wall = timing([sample["wall_ms"] for sample in report["samples"]], "ms")
            elif row == "R3":
                peak = value(f"R3-{version}-client-rss_peak_bytes", " reaped launch tree; owner unresolved")
                path = raw / f"conformance-{version}-good/report.json"
                if path.exists():
                    rounds = json.loads(path.read_text())["rounds"]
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
                    report = json.loads(path.read_text())
                    wall = timing([run["burst_duration_s"] * 1000 for run in report["rows"]],
                                  "ms burst")
                    cpu = timing([sum_known([snapshot_cpu_ms(run["snapshots"]["0"], legacy_timebase),
                                            sum(turn["client_cpu_ms"] for turn in run["turns"])])
                                  for run in report["rows"]], "ms CLI/reaped children + daemon lifetime")
            elif row in {"R5", "R6", "R7"}:
                offset = {"R5": "5", "R6": "15", "R7": "60"}[row]
                settled = value(f"{row}-{version}-daemon-{offset}s-rss_settled_bytes")
                footprint = value(f"{row}-{version}-daemon-{offset}s-footprint_bytes")
                path = raw / f"warm-{version}-n5/report.json"
                if path.exists():
                    runs = json.loads(path.read_text())["rows"]
                    cpu = timing([difference(snapshot_cpu_ms(run["snapshots"][offset], legacy_timebase),
                                             snapshot_cpu_ms(run["snapshots"]["0"], legacy_timebase))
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
                    report = json.loads(path.read_text())
                    if all("turn_cpu_ms" in run for run in report["runs"]):
                        cpu = "; ".join(
                            f"w{w}: {timing([run['turn_cpu_ms'] for run in report['runs'] if run['width'] == w], 'ms process+reaped children')}"
                            for w in (1, 2, 4, 8))
                    wall = "; ".join(
                        f"w{w}: {timing([run['turn_wall_ns']/1e6 for run in report['runs'] if run['width'] == w], 'ms turns')}"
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
                summaries = {n: raw / f"tui-{version}-{n}/summary.json" for n in (1000, 50000)}
                if all(path.exists() for path in summaries.values()):
                    cpu = "; ".join(
                        f"{n} rows: {timing([time_ms(sample, 'cpu_total_us') for sample in json.loads(summaries[n].read_text())['samples']], 'ms TUI process')}"
                        for n in (1000, 50000))
                    wall = "; ".join(
                        f"{n} rows: {timing(replay_wall_ms(json.loads(summaries[n].read_text())), 'ms replay sampling window')}"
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
