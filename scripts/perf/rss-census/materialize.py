#!/usr/bin/env python3
"""Materialize medians for the census and additive means for attribution."""

from __future__ import annotations

import argparse
from fractions import Fraction
from pathlib import Path

from conformance_rounds import LARGE, NO_TOOL
from measurements import (Census, ERRORS, OFFSETS, TOLERANCE_NS, VERSIONS, Unavailable, case as checked_case,
                          checked_peak, combined, field, number, observed_peak, require, sequence,
                          timed_snapshot)
from reconcile import check_document, check_entry, endpoints, within_limit
from report_table import timing
from run_seal import Run, save_output
from time_units import middle, ratio


def unavailable(cell, reason):
    return dict(cell, components=None, residual_bytes=None, status="UNRESOLVED", reason=reason)


def breakdown(cell, basis, parts, reconciled):
    residual = Fraction(cell["total_bytes"]) - sum(parts.values())
    return dict(cell, basis=basis, residual_bytes=ratio(residual),
                components=[dict(name=k, bytes=ratio(v)) for k, v in sorted(parts.items())],
                status="RECONCILED" if reconciled and within_limit(Fraction(cell["total_bytes"]), residual)
                else "UNRESOLVED")


def attribute(cell, totals, runs, basis, read):
    """A missing split never changes which totals contribute to the mean."""
    try:
        parts = [read(run, total) for run, total in zip(runs, totals)]
        keys = parts[0].keys()
        if not keys or any(p.keys() != keys for p in parts):
            return unavailable(cell, "different components across repetitions")
        if any(v < 0 for p in parts for v in p.values()):
            return unavailable(cell, "RSS below footprint")
    except ERRORS:
        return unavailable(cell, "missing or invalid simultaneous counters")
    complete = basis in ("private_plus_shared_envelope", "footprint_components") and all(
        within_limit(t, t - sum(p.values())) for t, p in zip(totals, parts))
    means = {k: Fraction(sum(p[k] for p in parts), len(parts)) for k in keys}
    return breakdown(cell, basis, means, complete)


def contrast(name, left, right, divisor=1):
    """The same subtraction applies to two means or two slopes."""
    def difference(a, b):
        return (Fraction(b) - Fraction(a)) / divisor

    cell = dict(id=name, is_delta=True, total_bytes=ratio(difference(left["total_bytes"], right["total_bytes"])),
                endpoints=endpoints(left) + endpoints(right))
    if not left["components"] or not right["components"]:
        return unavailable(cell, "endpoint breakdown unavailable")
    old, new = [{p["name"]: p["bytes"] for p in c["components"]} for c in (left, right)]
    if left["basis"] != right["basis"] or old.keys() != new.keys():
        return unavailable(cell, "different endpoint components")
    return breakdown(cell, left["basis"], {k: difference(old[k], new[k]) for k in old},
                     left["status"] == right["status"] == "RECONCILED")


def slopes(cells, arm, *, ab=False):
    result = {}
    for lo, hi in ((2, 4), (4, 8)):
        for phase in ("", "post-turn-", "post-close-"):
            suffix = phase + ("rss_settled_bytes" if phase else "rss_peak_bytes")
            left, right = [cells.get(f"R8-{arm}-daemon-w{w}-{suffix}") for w in (lo, hi)]
            if left and right:
                key = f"marginal-{lo}-to-{hi}-{suffix}"
                name = f"AB-{arm}-{key}" if ab else f"R8-{arm}-{phase}marginal-{lo}-to-{hi}"
                result[key] = contrast(name, left, right, hi - lo)
    return result


def bridge(footprint, rss):
    return dict(physical_footprint=footprint, rss_minus_footprint=rss - footprint)


def private(snap, rss=None):
    names = {"image_text": "private_image", "other_images": "private_image",
             "malloc": "private_malloc", "stacks": "private_stacks",
             "sqlite_shm": "private_sqlite_shm", "other_regions": "private_other"}
    raw = field(snap, "private_components_bytes")
    require(isinstance(raw, dict) and raw, "missing private components")
    require(("image_text" in raw) == ("other_images" in raw), "incomplete image counters")
    parts = {}
    for key in raw:
        name = names[key]
        parts[name] = parts.get(name, 0) + counter(raw, key)
    if rss is not None:
        parts["shared_file_envelope"] = rss - counter(snap, "rusage_v6", "footprint_bytes")
    return parts


def counter(sample, *keys):
    value = number(sample, *keys)
    require(type(value) is int, "invalid byte counter")
    return value


def paired_samples(run, field, peak):
    samples = sequence(run["tui"], "samples")
    if not peak and "painted_monotonic_ns" in run["tui"]:
        target = run["tui"]["painted_monotonic_ns"] + 2_000_000_000
        require(abs(samples[-1]["monotonic_ns"] - target) <= TOLERANCE_NS, "missed paired checkpoint")
    for s in samples:
        total = counter(s, "combined_" + field)
        try:
            pair = counter(s, field) + counter(s, "companion_" + field)
        except Unavailable:
            continue  # Keep the measured combined value without a split.
        require(total == pair, "inconsistent same-iteration process counters")
    return max(samples, key=lambda s: s["combined_" + field]) if peak else samples[-1]


class Memory:
    def __init__(self):
        self.cells = []
        self.medians = {}
        self.unavailable = {}

    def add(self, group, name, row, version, metric, sha, mode, read,
            basis=None, parts=None, *, missing=None, **extra):
        key = f"{row}-{version}-{name}-{metric}"
        try:
            require(not group.reason, group.reason)
            values = [read(run) for run in group.items]
            require(all(type(v) is int and 0 <= v < 1 << 64 for v in values), "invalid byte counter")
            mid, mad = middle(values)
            cell = dict(id=key, row=row, contender=version, metric=metric, n=len(values),
                        range_bytes=max(values) - min(values),
                        total_bytes=ratio(Fraction(sum(values), len(values))),
                        binary_sha256=sha, launch_mode=mode, **extra)
            cell = unavailable(cell, missing) if missing else attribute(cell, values, group.items, basis, parts)
            check_entry(cell)
        except ERRORS as error:
            self.unavailable[key] = str(error) if isinstance(error, Unavailable) else "invalid memory observation"
        else:
            self.cells.append(cell)
            self.medians[key] = dict(median_bytes=ratio(mid), spread_bytes=ratio(mad),
                                     n=len(values), peak_source=cell.get("peak_source"))

    def snapshots(self, group, name, row, version, sha, mode="persistent", **extra):
        self.add(group, name, row, version, "rss_settled_bytes", sha, mode,
                 lambda s: counter(s, "rusage_v6", "rss_bytes"), "private_plus_shared_envelope",
                 private, **extra)
        self.add(group, name, row, version, "footprint_bytes", sha, mode,
                 lambda s: counter(s, "rusage_v6", "footprint_bytes"), "footprint_components",
                 lambda s, _: private(s), **extra)

    def peak(self, streams, name, row, version, sha, mode, prefix="", **extra):
        def rss(sample):
            return counter(sample, prefix + "rss_bytes")
        peaks = streams.map(lambda samples: max(samples, key=rss))
        self.add(peaks, name, row, version, "rss_peak_bytes", sha, mode, rss, "footprint_bridge",
                 lambda p, t: bridge(counter(p, prefix + "footprint_bytes"), t), peak_source="sampled", **extra)

    def sampled(self, values, name, row, version, sha, mode):
        pair = dict(processes=2, combined_method="simultaneous_sample") if name == "combined" else {}
        self.add(values, name, row, version, "rss_peak_bytes", sha, mode, lambda v: v * 1024,
                 missing="no simultaneous footprint or regions", peak_source="sampled", **pair)

    def warm_and_widths(self, warm, widths, version, sha, client=None):
        for name in (("daemon", "client", "combined") if client else ("daemon",)):
            key = ("combined_simultaneous" if name == "combined" else name) + "_peak_rss_kib"
            values = warm.turns.map(lambda ts: max((combined if name == "combined" else observed_peak)(t, key) for t in ts))
            self.sampled(values, name, "R4", version, client if name == "client" else sha, "persistent")
        for offset, row in OFFSETS.items():
            extra = {"sample_offset_s": offset} if offset != "0" else {}
            self.snapshots(warm.snapshots[offset], f"daemon-{offset}s", row, version, sha, **extra)
        for width, group in widths.items():
            extra = dict(width=width, close_mode="native_rpc")
            name = f"daemon-w{width}"
            def samples(run):
                checked_peak(run)
                return run["samples"]
            self.peak(group.map(samples), name, "R8", version, sha, "persistent", **extra)
            for stage in ("post-turn", "post-close"):
                self.snapshots(group.map(lambda r: field(r, stage.replace("-", "_"))),
                               f"{name}-{stage}", "R8", version, sha, **extra)

    def conformance(self, data):
        for case in [None, *sorted(NO_TOOL)]:
            row, name = ("R2", f"client-conformance-{case}") if case else ("R3", "client")
            def read(run):
                peak = counter(checked_case(run, case or LARGE), "peak_rss_bytes")
                require(peak, "invalid peak")
                return peak
            self.add(data.rounds, name, row, data.version, "rss_peak_bytes", data.client, "one_shot",
                     read, missing="wait4 launch-tree owner unknown", peak_source="wait4_high_water",
                     peak_scope="reaped_launch_tree_max_hwm", **({} if case else dict(reply_bytes=1_114_112)))

    def live(self, data, row):
        version = data.version
        pair = data.pairs[row]
        extra = {"image_bytes": 49172} if row == "R11" else {}
        for metric, key in (("rss_peak_bytes", "rss_bytes"), ("rss_settled_bytes", "rss_bytes"),
                            ("footprint_bytes", "footprint_bytes")):
            peak = metric == "rss_peak_bytes"
            def contributions(s, _):
                counter(s, "pair_read_span_ns")
                return dict(tui_process=counter(s, key), daemon_process=counter(s, "companion_" + key))
            self.add(pair.map(lambda r: paired_samples(r, key, peak)), "tui-daemon-combined",
                     row, version, metric, data.tui, "tui_attached", lambda s: s["combined_" + key],
                     "two_process_sum", contributions, processes=2, combined_method="simultaneous_sample",
                     **(dict(peak_source="sampled") if peak else {}), **extra)
        name = "tui-live" if row == "R9" else "tui-image"
        for group, label, prefix, settled, sha in (
                (pair, "tui-paired", "", "settled", data.tui),
                (pair, "daemon-tui-attached", "companion_", "daemon_settled", data.daemon),
                (data.live[row], name, "", "settled", data.tui)):
            self.peak(group.map(lambda r: sequence(field(r, "tui"), "samples")),
                      label, row, version, sha, "tui_attached", prefix, **extra)
            self.snapshots(group.map(lambda r: field(r, "tui", settled)), label, row, version, sha,
                           "tui_attached", **extra)

    def replay(self, data, size):
        name = f"tui-{size}-rows"
        self.peak(data.streams[size], name, "R10", data.version, data.tui,
                  "tui_attached", transcript_rows=size)
        self.add(data.replays[size], name, "R10", data.version, "rss_settled_bytes", data.tui,
                 "tui_attached", lambda s: counter(s, "resident_bytes"), "footprint_bridge",
                 lambda s, t: bridge(counter(s, "phys_footprint_bytes"), t), transcript_rows=size)
        self.add(data.replays[size], name, "R10", data.version, "footprint_bytes", data.tui,
                 "tui_attached", lambda s: counter(s, "phys_footprint_bytes"),
                 missing="no replay region snapshot", transcript_rows=size)


def materialize(raw: Path) -> dict:
    run = Run(raw)
    memory = Memory()
    timings = {}
    for version in VERSIONS:
        data = Census(run, version)
        timings[version] = {f"R{i}": timing(data, f"R{i}") for i in range(1, 12)}
        memory.peak(data.idle_streams, "daemon", "R1",
                    version, data.daemon, "exec_idle")
        for offset in ("2s", "10s"):
            memory.snapshots(data.idle.map(lambda r: timed_snapshot(r, offset)),
                             f"daemon-{offset}", "R1", version, data.daemon, "exec_idle")
        for name in ("daemon", "client", "combined"):
            read = combined if name == "combined" else observed_peak
            values = data.small.map(lambda r: read(r, f"{name}_peak_rss_kib"))
            memory.sampled(values, name, "R2", version, data.client if name == "client" else data.daemon, "one_shot")
        memory.conformance(data)
        memory.warm_and_widths(data.warm, data.widths, version, data.daemon, data.client)
        for row in data.live:
            memory.live(data, row)
        for size in data.replays:
            memory.replay(data, size)
    cells = memory.cells
    deltas = []
    by_id = {cell["id"]: cell for cell in cells}

    for older, newer in (("971", "972"), ("972", "973")):
        left = by_id.get(f"R3-{older}-client-rss_peak_bytes")
        right = by_id.get(f"R3-{newer}-client-rss_peak_bytes")
        if left and right:
            deltas.append(contrast(f"R3-{older}-to-{newer}-cli-wait4", left, right))
    for version in VERSIONS:
        deltas.extend(slopes(by_id, version).values())
    for row, name in (("R1", "daemon-10s"), ("R4", "daemon-0s"),
                      ("R5", "daemon-5s"), ("R6", "daemon-15s"),
                      ("R7", "daemon-60s")):
        for older, newer in (("971", "972"), ("972", "973")):
            left = by_id.get(f"{row}-{older}-{name}-rss_settled_bytes")
            right = by_id.get(f"{row}-{newer}-{name}-rss_settled_bytes")
            if left and right:
                deltas.append(contrast(f"{row}-{older}-to-{newer}-rss-settled", left, right))
    for version in VERSIONS:
        left = by_id.get(f"R10-{version}-tui-1000-rows-rss_settled_bytes")
        right = by_id.get(f"R10-{version}-tui-50000-rows-rss_settled_bytes")
        if left and right:
            deltas.append(contrast(f"R10-{version}-1000-to-50000-rss", left, right))
    return run.output("main", cells=cells, deltas=deltas, medians=memory.medians,
                      unavailable=memory.unavailable, timing=timings)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    doc = materialize(args.raw)
    check_document(doc)
    save_output(args.output, doc)
    print(f"wrote {len(doc['cells'])} checked cells to {args.output}")


if __name__ == "__main__":
    main()
