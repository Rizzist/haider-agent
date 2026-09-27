#!/usr/bin/env python3
"""Reconcile every feature-only A/B memory cell and its measured contrasts."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from materialize import add_snapshot, base, bridge, middle, unresolved
from reconcile import MIB, check_document

ARMS = ("cap16-retain", "cap8-retain", "cap16-evict", "cap8-evict")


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


def materialize(root: Path, base_cells: Path | None = None) -> dict:
    cells: list[dict] = []
    deltas: list[dict] = []
    for arm in ARMS:
        warm = json.loads((root / arm / "warm/report.json").read_text())
        r8 = json.loads((root / arm / "r8/report.json").read_text())
        if not warm["hashes_unchanged"] or not r8["hashes_unchanged"]:
            raise ValueError(f"{arm}: binary hash changed")
        sha = warm["sha256_after"]
        if r8["sha256_after"] != sha:
            raise ValueError(f"{arm}: warm and R8 binary hashes disagree")
        wrows = warm["rows"]
        peak_values = [max(int(turn["daemon_peak_rss_kib"]) for turn in row["turns"]) * 1024
                       for row in wrows]
        peak = base("daemon", "R4", arm, "rss_peak_bytes", peak_values, sha,
                    "persistent", peak_source="sampled")
        cells.append(unresolved(peak, "warm turn sampler lacks same-time regions and footprint",
                                "Capture a synchronous region/footprint snapshot at the peak"))
        for row, offset in (("R4", "0"), ("R5", "4.5"), ("R5", "5"),
                            ("R5", "6"), ("R6", "15"), ("R7", "60")):
            extra = {"sample_offset_s": float(offset)} if row != "R4" else {}
            add_snapshot(cells, f"daemon-{offset}s", row, arm,
                         [item["snapshots"][offset] for item in wrows], sha,
                         "persistent", **extra)
        for width in (1, 2, 4, 8):
            runs = [run for run in r8["runs"] if run["width"] == width]
            if len(runs) != len(wrows):
                raise ValueError(f"{arm}: width {width} repeat count differs from warm")
            peaks = [max(run["samples"], key=lambda sample: sample["rss_bytes"])
                     for run in runs]
            peak = base(f"daemon-w{width}", "R8", arm, "rss_peak_bytes",
                        [sample["rss_bytes"] for sample in peaks], sha, "persistent",
                        peak_source="sampled", width=width, close_mode="native_rpc")
            median_peak, _ = middle([sample["rss_bytes"] for sample in peaks])
            sample = min(peaks, key=lambda value: abs(value["rss_bytes"] - median_peak))
            cells.append(bridge(peak, sample["footprint_bytes"],
                                caveat="in-flight peak lacks same-time subsystem snapshot"))
            for name, field in (("post-turn", "post_turn"), ("post-close", "post_close")):
                add_snapshot(cells, f"daemon-w{width}-{name}", "R8", arm,
                             [run[field] for run in runs], sha, "persistent",
                             width=width, close_mode="native_rpc")

    by_id = {cell["id"]: cell for cell in cells}
    baseline = ARMS[0]
    for arm in ARMS[1:]:
        for cell in cells:
            if cell["contender"] != arm:
                continue
            prefix = f"{cell['row']}-{arm}-"
            left_id = cell["id"].replace(prefix, f"{cell['row']}-{baseline}-", 1)
            deltas.append(contrast(f"AB-{baseline}-to-{arm}-{cell['id']}",
                                   by_id[left_id], cell))
    for arm in ARMS:
        for lower, upper in ((2, 4), (4, 8)):
            for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes",
                           "post-close-rss_settled_bytes"):
                left_id = f"R8-{arm}-daemon-w{lower}-{suffix}"
                right_id = f"R8-{arm}-daemon-w{upper}-{suffix}"
                deltas.append(contrast(f"AB-{arm}-marginal-{lower}-to-{upper}-{suffix}",
                                       by_id[left_id], by_id[right_id], upper - lower))
    for arm in ARMS[1:]:
        for lower, upper in ((2, 4), (4, 8)):
            for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes",
                           "post-close-rss_settled_bytes"):
                name = f"AB-{baseline}-to-{arm}-marginal-{lower}-to-{upper}-{suffix}"
                old = next(item for item in deltas if item["id"] ==
                           f"AB-{baseline}-marginal-{lower}-to-{upper}-{suffix}")
                new = next(item for item in deltas if item["id"] ==
                           f"AB-{arm}-marginal-{lower}-to-{upper}-{suffix}")
                # Marginals are already differences; retain their named region
                # terms and put any unknown ownership into the residual.
                old_parts = {part["name"]: part["bytes"] for part in old["components"]}
                new_parts = {part["name"]: part["bytes"] for part in new["components"]}
                common = old_parts.keys() == new_parts.keys()
                parts = ([{"name": key, "bytes": new_parts[key] - old_parts[key]}
                          for key in old_parts] if common else
                         [{"name": "measured_subsystem_delta", "bytes": 0}])
                total = new["total_bytes"] - old["total_bytes"]
                deltas.append({"id": name, "is_delta": True,
                               "basis": new["basis"] if common else "subsystem_delta",
                               "total_bytes": total, "components": parts,
                               "residual_bytes": total - sum(p["bytes"] for p in parts),
                               "left_binary_sha256": by_id[
                                   f"R8-{baseline}-daemon-w{upper}-{suffix}"].get("binary_sha256"),
                               "right_binary_sha256": by_id[
                                   f"R8-{arm}-daemon-w{upper}-{suffix}"].get("binary_sha256"),
                               "n_per_endpoint": min(old["n_per_endpoint"], new["n_per_endpoint"]),
                               "endpoint_mad_sum_bound_bytes":
                                   old["endpoint_mad_sum_bound_bytes"] + new["endpoint_mad_sum_bound_bytes"],
                               "status": "UNRESOLVED",
                               "reason": "A/B marginal ownership inherits unknown peak or private pages",
                               "next_measurement": "Capture matched per-session retained caches and allocator counters"})
    if base_cells:
        base_doc = json.loads(base_cells.read_text())
        base_by_id = {cell["id"]: cell for cell in base_doc["cells"]}
        for cell in cells:
            if cell["contender"] != baseline:
                continue
            old_id = cell["id"].replace(f"{cell['row']}-{baseline}-",
                                        f"{cell['row']}-973-", 1)
            if old_id in base_by_id:
                deltas.append(contrast(f"instrumentation-{cell['id']}",
                                       base_by_id[old_id], cell))
    document = {"schema": "rss-census-v1", "cells": cells, "deltas": deltas}
    check_document(document)
    return document


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ab-root", type=Path, required=True)
    parser.add_argument("--base-cells", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    document = materialize(args.ab_root, args.base_cells)
    args.output.write_text(json.dumps(document, indent=2) + "\n")
    print(f"wrote {len(document['cells'])} A/B cells and {len(document['deltas'])} deltas")


if __name__ == "__main__":
    main()
