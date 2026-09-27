#!/usr/bin/env python3
"""Reconcile R8 post-turn RSS against vmmap's default malloc-zone table."""

from __future__ import annotations

import argparse
from decimal import Decimal, ROUND_HALF_UP
import json
from pathlib import Path
import re
import statistics

from reconcile import check_document

SIZE = re.compile(r"^(\d+(?:\.\d+)?)([KMG]?)$")
UNITS = {"": 1, "K": 1024, "M": 1 << 20, "G": 1 << 30}


def quantity(value: str) -> int:
    match = SIZE.fullmatch(value)
    if not match:
        raise ValueError(f"unrecognized vmmap quantity {value!r}")
    return int((Decimal(match[1]) * UNITS[match[2]]).to_integral_value(rounding=ROUND_HALF_UP))


def zone(summary: str) -> dict:
    rows = [line.split() for line in summary.splitlines()
            if line.strip().startswith("DefaultMallocZone_")]
    if len(rows) != 1 or len(rows[0]) != 10:
        raise ValueError(f"expected one complete default malloc zone row, got {len(rows)}")
    row = rows[0]
    resident = quantity(row[2])
    allocated = quantity(row[6])
    if allocated > resident:
        raise ValueError("default zone live allocations exceed resident bytes")
    return {"zone_name": row[0], "virtual_bytes": quantity(row[1]),
            "resident_bytes": resident, "dirty_bytes": quantity(row[3]),
            "allocation_count": int(row[5]), "live_allocated_bytes": allocated,
            "reported_fragmentation_bytes": quantity(row[7]),
            "reported_fragmentation_percent": int(row[8].rstrip("%")),
            "region_count": int(row[9]),
            "rounding_note": "vmmap prints K and one-decimal M values; resident minus allocated uses those displayed quantities"}


def middle(values: list[int]) -> tuple[int, int]:
    median = int(statistics.median(values))
    return median, int(statistics.median(abs(value - median) for value in values))


def cell(version: str, width: int, metric: str, rows: list[dict], sha: str,
         stage: str = "post_turn") -> dict:
    key = "rss_bytes" if metric == "rss_settled_bytes" else "footprint_bytes"
    values = [run[stage]["rusage_v6"][key] for run in rows]
    total, spread = middle(values)
    representative = min(rows, key=lambda run: abs(run[stage]["rusage_v6"][key] - total))
    z = representative[f"zone_{stage}"]
    other = total - z["resident_bytes"]
    if other < 0:
        raise ValueError("vmmap malloc-zone resident exceeds process total")
    basis = "malloc_zone_rss" if key == "rss_bytes" else "malloc_zone_footprint"
    suffix = f"-{metric}" if stage == "post_turn" else f"-post-close-{metric}"
    result = {"id": f"R8-vmmap-{version}-w{width}{suffix}", "row": "R8",
              "contender": version, "metric": metric, "total_bytes": total,
              "n": len(rows), "spread_bytes": spread, "binary_sha256": sha,
              "launch_mode": "persistent", "width": width, "close_mode": "native_rpc",
              "instrumentation_overhead_bytes": "diagnostic-only vmmap after turn; primary peak uses separate uninstrumented runs",
              "diagnostic_only": True, "stage": stage, "basis": basis,
              "components": [{"name": "zone_live_allocated", "bytes": z["live_allocated_bytes"]},
                             {"name": "zone_free_but_resident",
                              "bytes": z["resident_bytes"] - z["live_allocated_bytes"]},
                             {"name": "other_rss" if key == "rss_bytes" else "other_footprint",
                              "bytes": other}],
              "residual_bytes": 0, "status": "UNRESOLVED",
              "reason": "other process bytes and nested malloc owners remain broad; vmmap zone columns are rounded",
              "next_measurement": "Correlate same-phase feature retention trace with malloc_zone_statistics",
              "non_additive": {"vmmap_reported_fragmentation_bytes": z["reported_fragmentation_bytes"],
                               "vmmap_reported_fragmentation_percent": z["reported_fragmentation_percent"],
                               "physical_footprint_bytes": representative[stage]["rusage_v6"]["footprint_bytes"]
                               if key == "rss_bytes" else None,
                               "libproc_malloc_tags_resident_bytes":
                                   representative[stage]["malloc_tags_resident_bytes"]}}
    return result


def contrast(name: str, left: dict, right: dict, divisor: int = 1) -> dict:
    if left["basis"] != right["basis"]:
        raise ValueError("contrasting different vmmap-zone bases")
    old = {part["name"]: part["bytes"] for part in left["components"]}
    new = {part["name"]: part["bytes"] for part in right["components"]}
    total = (right["total_bytes"] - left["total_bytes"]) // divisor
    parts = [{"name": key, "bytes": (new[key] - old[key]) // divisor} for key in old]
    return {"id": name, "is_delta": True, "basis": left["basis"],
            "total_bytes": total, "components": parts,
            "residual_bytes": total - sum(part["bytes"] for part in parts),
            "left_binary_sha256": left["binary_sha256"],
            "right_binary_sha256": right["binary_sha256"],
            "n_per_endpoint": min(left["n"], right["n"]),
            "endpoint_mad_sum_bound_bytes":
                (left["spread_bytes"] + right["spread_bytes"]) // divisor,
            "status": "UNRESOLVED",
            "reason": "post-turn vmmap zone split is rounded and other process bytes remain unattributed",
            "next_measurement": "Pair feature retention and allocator zone statistics with post-turn vmmap"}


def materialize(raw: Path) -> dict:
    cells = []
    for version in ("971", "972", "973"):
        report = json.loads((raw / f"r8-{version}-w4w8-vmmap-n5/report.json").read_text())
        if not report["hashes_unchanged"]:
            raise ValueError(f"{version} binary changed")
        for width in (4, 8):
            runs = [run for run in report["runs"] if run["width"] == width]
            if len(runs) != 5:
                raise ValueError(f"{version} width {width} has {len(runs)} repeats")
            for run in runs:
                for stage in ("post_turn", "post_close"):
                    command = run[stage]["vmmap_command"]
                    if command.get("exit_code") != 0:
                        raise ValueError(f"{version} width {width} {stage} vmmap failed: {command.get('stderr')}")
                    run[f"zone_{stage}"] = zone(command["stdout"])
            for stage in ("post_turn", "post_close"):
                for metric in ("rss_settled_bytes", "footprint_bytes"):
                    cells.append(cell(version, width, metric, runs, report["sha256_after"], stage))
    by_id = {row["id"]: row for row in cells}
    deltas = []
    for version in ("971", "972", "973"):
        for metric in ("rss_settled_bytes", "footprint_bytes"):
            for stage in ("post_turn", "post_close"):
                suffix = f"-{metric}" if stage == "post_turn" else f"-post-close-{metric}"
                left = by_id[f"R8-vmmap-{version}-w4{suffix}"]
                right = by_id[f"R8-vmmap-{version}-w8{suffix}"]
                delta_suffix = metric if stage == "post_turn" else f"post-close-{metric}"
                deltas.append(contrast(f"R8-vmmap-{version}-marginal-4-to-8-{delta_suffix}",
                                       left, right, 4))
            for width in (4, 8):
                left = by_id[f"R8-vmmap-{version}-w{width}-{metric}"]
                right = by_id[f"R8-vmmap-{version}-w{width}-post-close-{metric}"]
                deltas.append(contrast(f"R8-vmmap-{version}-w{width}-native-close-{metric}",
                                       left, right))
    by_delta = {row["id"]: row for row in deltas}
    for older, newer in (("971", "972"), ("972", "973")):
        for metric in ("rss_settled_bytes", "footprint_bytes"):
            for stage in ("post_turn", "post_close"):
                delta_suffix = metric if stage == "post_turn" else f"post-close-{metric}"
                old = by_delta[f"R8-vmmap-{older}-marginal-4-to-8-{delta_suffix}"]
                new = by_delta[f"R8-vmmap-{newer}-marginal-4-to-8-{delta_suffix}"]
                old_parts = {part["name"]: part["bytes"] for part in old["components"]}
                new_parts = {part["name"]: part["bytes"] for part in new["components"]}
                parts = [{"name": key, "bytes": new_parts[key] - old_parts[key]} for key in old_parts]
                total = new["total_bytes"] - old["total_bytes"]
                deltas.append({"id": f"R8-vmmap-{older}-to-{newer}-marginal-{delta_suffix}",
                           "is_delta": True, "basis": old["basis"], "total_bytes": total,
                           "components": parts,
                           "residual_bytes": total - sum(part["bytes"] for part in parts),
                           "left_binary_sha256": old["right_binary_sha256"],
                           "right_binary_sha256": new["right_binary_sha256"],
                           "n_per_endpoint": min(old["n_per_endpoint"], new["n_per_endpoint"]),
                           "endpoint_mad_sum_bound_bytes":
                               old["endpoint_mad_sum_bound_bytes"] + new["endpoint_mad_sum_bound_bytes"],
                           "status": "UNRESOLVED",
                           "reason": "diagnostic post-turn zone counters are rounded, peak owner is unsampled",
                           "next_measurement": "Capture matching peak allocator-zone and feature retention counters"})
    document = {"schema": "rss-census-v1", "cells": cells, "deltas": deltas}
    check_document(document)
    return document


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = materialize(args.raw)
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {len(result['cells'])} vmmap-zone cells and {len(result['deltas'])} deltas")


if __name__ == "__main__":
    main()
