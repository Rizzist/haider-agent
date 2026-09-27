#!/usr/bin/env python3
"""Reconcile separate R4-end vmmap diagnostics without replacing headline rows."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from reconcile import check_document
from vmmap_zone import middle, zone


def materialize(raw: Path, main_cells: Path) -> dict:
    main = {row["id"]: row for row in json.loads(main_cells.read_text())["cells"]}
    cells = []
    for version in ("971", "972", "973"):
        report = json.loads((raw / f"warm-vmmap-{version}-n5/report.json").read_text())
        if not report["hashes_unchanged"] or len(report["rows"]) != 5:
            raise ValueError(f"{version}: hash or repeat check failed")
        rows = report["rows"]
        for row in rows:
            command = row["snapshots"]["0"]["vmmap_command"]
            if command.get("exit_code") != 0:
                raise ValueError(f"{version}: R4 vmmap failed: {command.get('stderr')}")
            row["zone"] = zone(command["stdout"])
        for metric, key in (("rss_settled_bytes", "rss_bytes"),
                            ("footprint_bytes", "footprint_bytes")):
            values = [row["snapshots"]["0"]["rusage_v6"][key] for row in rows]
            total, spread = middle(values)
            representative = min(rows, key=lambda row:
                                 abs(row["snapshots"]["0"]["rusage_v6"][key] - total))
            z = representative["zone"]
            other = total - z["resident_bytes"]
            if other < 0:
                raise ValueError(f"{version}: zone resident exceeds {metric}")
            headline = main[f"R4-{version}-daemon-0s-{metric}"]
            components = [{"name": "zone_live_allocated", "bytes": z["live_allocated_bytes"]},
                          {"name": "zone_free_but_resident",
                           "bytes": z["resident_bytes"] - z["live_allocated_bytes"]},
                          {"name": "other_rss" if key == "rss_bytes" else "other_footprint",
                           "bytes": other}]
            cells.append({"id": f"R4-vmmap-{version}-{metric}", "row": "R4",
                          "contender": version, "metric": metric, "total_bytes": total,
                          "n": len(rows), "spread_bytes": spread,
                          "binary_sha256": report["sha256_after"],
                          "launch_mode": "persistent", "diagnostic_only": True,
                          "basis": "malloc_zone_rss" if key == "rss_bytes" else "malloc_zone_footprint",
                          "components": components, "residual_bytes": 0,
                          "status": "UNRESOLVED",
                          "reason": "slow diagnostic and loaded burst durations can cross the five-second idle callback; other process bytes remain broad",
                          "next_measurement": "Repeat same zone snapshot inside a quiet sub-five-second burst and pair with feature retention trace",
                          "instrumentation_overhead_bytes": total - headline["total_bytes"],
                          "instrumentation_overhead_mad_bound_bytes": spread + headline["spread_bytes"],
                          "non_additive": {"vmmap_reported_fragmentation_bytes":
                                               z["reported_fragmentation_bytes"],
                                           "burst_duration_s": [row["burst_duration_s"] for row in rows],
                                           "probe_complete_offset_s":
                                               [row["snapshots"]["0"]["actual_offset_s"] for row in rows]}})
    by_id = {row["id"]: row for row in cells}
    deltas = []
    for older, newer in (("971", "972"), ("972", "973")):
        for metric in ("rss_settled_bytes", "footprint_bytes"):
            left = by_id[f"R4-vmmap-{older}-{metric}"]
            right = by_id[f"R4-vmmap-{newer}-{metric}"]
            old = {part["name"]: part["bytes"] for part in left["components"]}
            new = {part["name"]: part["bytes"] for part in right["components"]}
            parts = [{"name": name, "bytes": new[name] - old[name]} for name in old]
            total = right["total_bytes"] - left["total_bytes"]
            deltas.append({"id": f"R4-vmmap-{older}-to-{newer}-{metric}", "is_delta": True,
                           "basis": left["basis"], "total_bytes": total,
                           "components": parts,
                           "residual_bytes": total - sum(part["bytes"] for part in parts),
                           "left_binary_sha256": left["binary_sha256"],
                           "right_binary_sha256": right["binary_sha256"],
                           "n_per_endpoint": min(left["n"], right["n"]),
                           "endpoint_mad_sum_bound_bytes":
                               left["spread_bytes"] + right["spread_bytes"],
                           "status": "UNRESOLVED",
                           "reason": "diagnostic burst timing differs from the uninstrumented warm headline",
                           "next_measurement": "Quiet sub-five-second warm vmmap/allocator capture"})
    result = {"schema": "rss-census-v1", "cells": cells, "deltas": deltas}
    check_document(result)
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--main-cells", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = materialize(args.raw, args.main_cells)
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {len(result['cells'])} warm diagnostic cells and {len(result['deltas'])} deltas")


if __name__ == "__main__":
    main()
