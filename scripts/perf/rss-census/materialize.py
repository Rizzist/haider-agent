#!/usr/bin/env python3
"""Turn raw census repetitions into mechanically checked additive cells.

This deliberately preserves unknowns: a peak without a synchronous region
snapshot gets a footprint bridge if both counters were sampled together, or
an explicit unresolved residual. It never imports the historical B values.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics

from conformance_rounds import NO_TOOL
from measurements import (Census, Group, OFFSETS, VERSIONS, Unavailable, field,
                          number, read_json, require, sequence)
from reconcile import check_document, check_entry, MIB


def middle(values: list[int]) -> tuple[int, int]:
    median = int(statistics.median(values))
    return median, int(statistics.median(abs(value - median) for value in values))


def base(name: str, row: str, version: str, metric: str, values: list[int], sha: str,
         mode: str, **extra: object) -> dict:
    require(all(type(v) is int and 0 <= v < 1 << 64 for v in values), "invalid byte counter")
    total, spread = middle(values)
    return dict(id=f"{row}-{version}-{name}-{metric}", row=row, contender=version,
                metric=metric, total_bytes=total, n=len(values), spread_bytes=spread,
                binary_sha256=sha, launch_mode=mode,
                instrumentation_overhead_bytes="not measured; diagnostic region snapshots excluded from primary peaks",
                **extra)


def unresolved(cell: dict, why: str, next_measurement: str) -> dict:
    cell.update(basis="rss_regions", components=[{"name": "other_regions", "bytes": 0}],
                residual_bytes=cell["total_bytes"], status="UNRESOLVED", reason=why,
                next_measurement=next_measurement)
    return cell


def bridge(cell: dict, footprint: int, *, caveat: str | None = None) -> dict:
    cell.update(basis="footprint_bridge", components=[
        {"name": "physical_footprint", "bytes": footprint},
        {"name": "rss_minus_footprint", "bytes": cell["total_bytes"] - footprint},
    ], residual_bytes=0, status="UNRESOLVED" if caveat else "RECONCILED")
    if caveat:
        cell.update(reason=caveat, next_measurement="Take synchronous heap/region snapshot at the peak")
    return cell


def private(cell: dict, snap: dict, footprint_only: bool = False) -> dict:
    mapping = {"image_text": "private_image", "other_images": "private_image",
               "malloc": "private_malloc", "stacks": "private_stacks",
               "sqlite_shm": "private_sqlite_shm", "other_regions": "private_other"}
    components: dict[str, int] = {}
    for key, value in snap["private_components_bytes"].items():
        components[mapping[key]] = components.get(mapping[key], 0) + value
    if not footprint_only:
        components["shared_file_envelope"] = cell["total_bytes"] - snap["rusage_v6"]["footprint_bytes"]
    cell["basis"] = "footprint_components" if footprint_only else "private_plus_shared_envelope"
    cell["components"] = [{"name": key, "bytes": value} for key, value in components.items()]
    cell["residual_bytes"] = cell["total_bytes"] - sum(components.values())
    cell["non_additive"] = {"raw_region_resident_sum_bytes": snap["region_resident_sum_bytes"],
                            "malloc_tags_resident_bytes": snap["malloc_tags_resident_bytes"]}
    limit = max(MIB, int(abs(cell["total_bytes"]) * .05))
    if abs(cell["residual_bytes"]) > limit:
        cell.update(status="UNRESOLVED", reason="libproc private region sum misses process-owned pages",
                    next_measurement="Inspect full vmmap/private summary on this exact PID and correlate allocator zones")
    else:
        cell["status"] = "RECONCILED"
    return cell


def representative(snaps: list[dict], field: str) -> dict:
    target, _ = middle([snap["rusage_v6"][field] for snap in snaps])
    return min(snaps, key=lambda snap: abs(snap["rusage_v6"][field] - target))


def add_snapshot(cells: list[dict], name: str, row: str, version: str,
                 snaps: list[dict], sha: str, mode: str, **extra: object) -> None:
    for metric, field, fp in (("rss_settled_bytes", "rss_bytes", False),
                              ("footprint_bytes", "footprint_bytes", True)):
        values = [snap["rusage_v6"][field] for snap in snaps]
        cell = base(name, row, version, metric, values, sha, mode, **extra)
        private(cell, representative(snaps, field), fp)
        cells.append(cell)


def add_tui_pair(cells: list[dict], report: dict, row: str, version: str,
                 tui_sha: str, daemon_sha: str, **extra: object) -> None:
    """Keep the two process contributions from the same sampler iteration."""
    runs = report["rows"]
    for run in runs:
        for sample in run["tui"]["samples"]:
            for metric in ("rss", "footprint"):
                if sample[f"combined_{metric}_bytes"] != (
                        sample[f"{metric}_bytes"] + sample[f"companion_{metric}_bytes"]):
                    raise ValueError("combined TUI value disagrees with same-iteration process counters")
    peaks = [max(run["tui"]["samples"], key=lambda sample: sample["combined_rss_bytes"])
             for run in runs]
    settled = [run["tui"]["samples"][-1] for run in runs]
    for metric, samples, field, tui_field, daemon_field in (
        ("rss_peak_bytes", peaks, "combined_rss_bytes", "rss_bytes", "companion_rss_bytes"),
        ("rss_settled_bytes", settled, "combined_rss_bytes", "rss_bytes", "companion_rss_bytes"),
        ("footprint_bytes", settled, "combined_footprint_bytes", "footprint_bytes", "companion_footprint_bytes"),
    ):
        cell = base("tui-daemon-combined", row, version, metric,
                    [sample[field] for sample in samples], tui_sha, "tui_attached",
                    processes=2, combined_method="simultaneous_sample", **extra)
        if metric == "rss_peak_bytes":
            cell["peak_source"] = "sampled"
        chosen = min(samples, key=lambda sample: abs(sample[field] - cell["total_bytes"]))
        cell.update(basis="two_process_sum", components=[
            {"name": "tui_process", "bytes": chosen[tui_field]},
            {"name": "daemon_process", "bytes": chosen[daemon_field]},
        ], residual_bytes=0, status="UNRESOLVED",
            reason="process contributions are synchronous; subsystem ownership at this pair peak is not captured",
            next_measurement="capture both processes' region/allocator counters at the combined peak",
            non_additive={"daemon_binary_sha256": daemon_sha,
                          "pair_read_span_ns": chosen["pair_read_span_ns"]})
        # For even n the median can lie between observations; keep the signed bridge explicit.
        cell["residual_bytes"] = cell["total_bytes"] - sum(p["bytes"] for p in cell["components"])
        cells.append(cell)
    add_snapshot(cells, "daemon-tui-attached", row, version,
                 [run["tui"]["daemon_settled"] for run in runs], daemon_sha,
                 "tui_attached", **extra)
    for process_name, field, footprint_field, binary_sha in (
        ("tui-paired", "rss_bytes", "footprint_bytes", tui_sha),
        ("daemon-tui-attached", "companion_rss_bytes", "companion_footprint_bytes", daemon_sha),
    ):
        samples = [max(run["tui"]["samples"], key=lambda sample: sample[field]) for run in runs]
        cell = base(process_name, row, version, "rss_peak_bytes",
                    [sample[field] for sample in samples], binary_sha, "tui_attached",
                    peak_source="sampled", **extra)
        chosen = min(samples, key=lambda sample: abs(sample[field] - cell["total_bytes"]))
        cells.append(bridge(cell, chosen[footprint_field],
                            caveat="paired TUI run peak lacks same-time subsystem capture"))
    add_snapshot(cells, "tui-paired", row, version,
                 [run["tui"]["settled"] for run in runs], tui_sha,
                 "tui_attached", **extra)


def contrast(name: str, left: dict, right: dict, divisor: int = 1) -> dict:
    """Subtract additive endpoints, leaving any unowned bytes in the residual."""
    total = (right["total_bytes"] - left["total_bytes"]) // divisor
    if left["basis"] == right["basis"] and left["basis"] in {
        "footprint_bridge", "private_plus_shared_envelope", "footprint_components"
    }:
        old = {part["name"]: part["bytes"] for part in left["components"]}
        new = {part["name"]: part["bytes"] for part in right["components"]}
        if old.keys() == new.keys():
            basis = left["basis"]
            components = [{"name": key, "bytes": (new[key] - old[key]) // divisor}
                          for key in old]
        else:
            basis = "subsystem_delta"
            components = [{"name": "measured_subsystem_delta", "bytes": 0}]
    else:
        basis = "subsystem_delta"
        components = [{"name": "measured_subsystem_delta", "bytes": 0}]
    residual = total - sum(part["bytes"] for part in components)
    complete = (basis != "subsystem_delta" and left["status"] == right["status"] == "RECONCILED"
                and abs(residual) <= max(MIB, abs(total) * .05))
    result = {"id": name, "is_delta": True, "basis": basis, "total_bytes": total,
              "components": components, "residual_bytes": residual,
              "left_binary_sha256": left["binary_sha256"],
              "right_binary_sha256": right["binary_sha256"],
              "n_per_endpoint": min(left["n"], right["n"]),
              "endpoint_mad_sum_bound_bytes":
                  (left["spread_bytes"] + right["spread_bytes"]) // divisor,
              "status": "RECONCILED" if complete else "UNRESOLVED"}
    if not complete:
        result.update(reason="one or both endpoints lack synchronous subsystem ownership",
                      next_measurement="Capture allocator and retained-cache snapshots on both arms at the same phase")
    return result


class Memory:
    """Commit a complete measurement or record its reason without emitting a cell."""

    def __init__(self):
        self.cells = []
        self.unavailable = {}

    def add(self, group, prefix, build, metrics=("rss_peak_bytes",)):
        pending = []
        try:
            require(not group.reason, group.reason)
            build(pending, group.items)
            for cell in pending:
                check_entry(cell)
        except (Unavailable, KeyError, TypeError, ValueError, IndexError, AttributeError, ArithmeticError) as error:
            reason = str(error) if isinstance(error, Unavailable) else "invalid memory observation"
            for metric in metrics:
                self.unavailable[f"{prefix}-{metric}"] = reason
        else:
            self.cells.extend(pending)

    def snapshots(self, group, name, row, version, sha, mode="persistent", **extra):
        self.add(group, f"{row}-{version}-{name}",
                 lambda out, snaps: add_snapshot(out, name, row, version, snaps, sha, mode, **extra),
                 ("rss_settled_bytes", "footprint_bytes"))

    def peak(self, streams, name, row, version, sha, mode, **extra):
        def build(out, runs):
            peaks = [max(samples, key=lambda s: number(s, "rss_bytes")) for samples in runs]
            cell = base(name, row, version, "rss_peak_bytes", [p["rss_bytes"] for p in peaks],
                        sha, mode, peak_source="sampled", **extra)
            chosen = min(peaks, key=lambda p: abs(p["rss_bytes"] - cell["total_bytes"]))
            out.append(bridge(cell, number(chosen, "footprint_bytes"),
                              caveat="peak lacks synchronous subsystem snapshot"))
        self.add(streams, f"{row}-{version}-{name}", build)

    def sampled(self, values, name, row, version, sha, mode, client=None):
        def build(out, samples):
            extra = {}
            if name == "combined":
                extra.update(processes=2, combined_method="simultaneous_sample",
                             binary_identities={"daemon": sha, "client": client})
            cell = base(name, row, version, "rss_peak_bytes", [v * 1024 for v in samples],
                        sha, mode, peak_source="sampled", **extra)
            out.append(unresolved(cell, "sampler has no synchronous footprint or regions",
                                  "Capture both process footprints at the peak"))
        self.add(values, f"{row}-{version}-{name}", build)

    def warm_and_widths(self, warm, widths, version, sha, client=None):
        for name in (("daemon", "client", "combined") if client else ("daemon",)):
            key = ("combined_simultaneous" if name == "combined" else name) + "_peak_rss_kib"
            values = warm.turns.map(lambda ts: max(number(t, key) for t in ts))
            self.sampled(values, name, "R4", version, client if name == "client" else sha,
                         "persistent", client)
        for offset, row in OFFSETS.items():
            extra = {"sample_offset_s": float(offset)} if offset != "0" else {}
            self.snapshots(warm.snapshots[offset], f"daemon-{offset}s", row, version, sha, **extra)
        for width, group in widths.items():
            extra = dict(width=width, close_mode="native_rpc")
            name = f"daemon-w{width}"
            self.peak(group.map(lambda r: sequence(r, "samples")), name, "R8", version, sha,
                      "persistent", **extra)
            for stage in ("post-turn", "post-close"):
                self.snapshots(group.map(lambda r: field(r, stage.replace("-", "_"))),
                               f"{name}-{stage}", "R8", version, sha, **extra)

    def conformance(self, data):
        for case in [None, *sorted(NO_TOOL)]:
            row, name = ("R2", f"client-conformance-{case}") if case else ("R3", "client")
            def build(out, items):
                cases = [field(r, "no_tool", case) for r in items] if case else [r["large_reply"] for r in items]
                require(all(c["status"] == "PASS" for c in cases), "incomplete result")
                values = [number(c, "evidence", "peak_rss_bytes") for c in cases]
                require(all(values), "invalid peak")
                extra = dict(diagnostic_only=True, conformance_statuses=[c["status"] for c in cases]) if case else dict(reply_bytes=1_114_112)
                peak = base(name, row, data.version, "rss_peak_bytes", values, data.client,
                            "one_shot", peak_source="wait4_high_water", peak_scope="reaped_launch_tree_max_hwm",
                            peak_owner="UNRESOLVED", binary_identities={"launch_root": data.client,
                                                                       "daemon": data.daemon}, **extra)
                out.append(unresolved(peak, "wait4 launch-tree peak owner is unknown",
                                      "Capture a synchronous region snapshot at the peak"))
            self.add(data.rounds, f"{row}-{data.version}-{name}", build)

    def live(self, data, row):
        version = data.version
        def pair(out, runs):
            extra = {"image_bytes": runs[0]["png"]["bytes"]} if row == "R11" else {}
            add_tui_pair(out, {"rows": runs}, row, version, data.tui, data.daemon, **extra)
        self.add(data.pairs[row], f"{row}-{version}-tui-daemon-combined", pair,
                 ("rss_peak_bytes", "rss_settled_bytes", "footprint_bytes"))
        live = data.live[row]
        name = "tui-live" if row == "R9" else "tui-image"
        extra = {"image_bytes": 49172} if row == "R11" else {}
        self.peak(live.map(lambda r: sequence(field(r, "tui"), "samples")),
                  name, row, version, data.tui, "tui_attached", **extra)
        self.snapshots(live.map(lambda r: field(r, "tui", "settled")), name, row, version,
                       data.tui, "tui_attached", **extra)

    def replay(self, data, size):
        name = f"tui-{size}-rows"
        self.peak(data.streams[size], name, "R10", data.version, data.tui,
                  "tui_attached", transcript_rows=size)
        def settled(out, samples):
            def cell(metric, key):
                return base(name, "R10", data.version, metric, [number(s, key) for s in samples],
                            data.tui, "tui_attached", transcript_rows=size)
            rss = cell("rss_settled_bytes", "resident_bytes")
            chosen = min(samples, key=lambda s: abs(s["resident_bytes"] - rss["total_bytes"]))
            out.append(bridge(rss, chosen["phys_footprint_bytes"],
                              caveat="TUI replay lacks synchronous subsystem snapshot"))
            fp = cell("footprint_bytes", "phys_footprint_bytes")
            fp.update(basis="footprint_components", components=[
                {"name": "tui_private_unattributed", "bytes": fp["total_bytes"]}],
                residual_bytes=0, status="UNRESOLVED",
                reason="TUI replay probe did not capture private region/allocator owners",
                next_measurement="Capture libproc regions and allocator statistics while TUI is settled")
            out.append(fp)
        self.add(data.replays[size], f"R10-{data.version}-{name}", settled,
                 ("rss_settled_bytes", "footprint_bytes"))


def materialize(raw: Path) -> dict:
    memory = Memory()
    for version in VERSIONS:
        data = Census(raw, version)
        memory.peak(data.idle.map(lambda r: sequence(r, "samples")), "daemon", "R1",
                    version, data.daemon, "exec_idle")
        for offset in ("2s", "10s"):
            memory.snapshots(data.idle.map(lambda r: field(r, "snapshots", offset)),
                             f"daemon-{offset}", "R1", version, data.daemon, "exec_idle")
        for name in ("daemon", "client", "combined"):
            memory.sampled(data.small.map(lambda r: number(r, f"{name}_peak_rss_kib")),
                           name, "R2", version, data.client if name == "client" else data.daemon,
                           "one_shot", data.client)
        memory.conformance(data)
        diagnostic = read_json(raw / f"m1-{version}-retained/attribution.json")
        if diagnostic is not None:
            def capture(out, items):
                require(diagnostic["binary_sha256"] == data.daemon, "build hash mismatch")
                snap = diagnostic["regions"]
                cell = base("daemon-region-diagnostic", "R3", version, "rss_region_capture_bytes",
                            [snap["rusage_v6"]["rss_bytes"]], data.daemon,
                            "one_shot", reply_bytes=1_114_112, diagnostic_only=True)
                out.append(private(cell, snap))
            memory.add(Group([diagnostic]), f"R3-{version}-daemon-region-diagnostic", capture,
                       ("rss_region_capture_bytes",))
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
        left = by_id.get(f"R3-{older}-daemon-region-diagnostic-rss_region_capture_bytes")
        right = by_id.get(f"R3-{newer}-daemon-region-diagnostic-rss_region_capture_bytes")
        if left and right:
            deltas.append(contrast(f"R3-{older}-to-{newer}-daemon-region-diagnostic", left, right))
    for version in VERSIONS:
        for lo, hi in ((2, 4), (4, 8)):
            left = by_id.get(f"R8-{version}-daemon-w{lo}-rss_peak_bytes")
            right = by_id.get(f"R8-{version}-daemon-w{hi}-rss_peak_bytes")
            if left and right:
                deltas.append(contrast(f"R8-{version}-marginal-{lo}-to-{hi}", left, right, hi - lo))
            for stage in ("post-turn", "post-close"):
                left = by_id.get(f"R8-{version}-daemon-w{lo}-{stage}-rss_settled_bytes")
                right = by_id.get(f"R8-{version}-daemon-w{hi}-{stage}-rss_settled_bytes")
                if left and right:
                    deltas.append(contrast(f"R8-{version}-{stage}-marginal-{lo}-to-{hi}",
                                        left, right, hi - lo))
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
    return {"schema": "rss-census-v1", "cells": cells, "deltas": deltas, "unavailable": memory.unavailable}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    doc = materialize(args.raw)
    check_document(doc)
    args.output.write_text(json.dumps(doc, indent=2) + "\n")
    print(f"wrote {len(doc['cells'])} checked cells to {args.output}")


if __name__ == "__main__":
    main()
