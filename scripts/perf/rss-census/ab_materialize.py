#!/usr/bin/env python3
"""Reconcile every feature-only A/B memory cell and its measured contrasts."""

from __future__ import annotations

import argparse
from pathlib import Path

from materialize import Memory, contrast
from measurements import ARMS, Census
from run_seal import Run, load_output, save_output
from ab_report import rows
from reconcile import check_document


def materialize(root: Path, base_cells: Path | None = None) -> dict:
    memory = Memory()
    run = Run(root)
    table = []
    for arm in ARMS:
        data = Census(run, arm)
        memory.warm_and_widths(data.warm, data.widths, arm, data.daemon)
        table.extend(rows(arm, data.warm, data.widths, memory))
    cells, deltas = memory.cells, []
    baseline, *others = ARMS
    by_id = {cell["id"]: cell for cell in cells}
    for arm in others:
        for cell in cells:
            if cell["contender"] != arm:
                continue
            prefix = f"{cell['row']}-{arm}-"
            left_id = cell["id"].replace(prefix, f"{cell['row']}-{baseline}-", 1)
            if left_id in by_id:
                deltas.append(contrast(f"AB-{baseline}-to-{arm}-{cell['id']}", by_id[left_id], cell))
    for arm in ARMS:
        for lower, upper in ((2, 4), (4, 8)):
            for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes",
                           "post-close-rss_settled_bytes"):
                left_id = f"R8-{arm}-daemon-w{lower}-{suffix}"
                right_id = f"R8-{arm}-daemon-w{upper}-{suffix}"
                if left_id not in by_id or right_id not in by_id:
                    continue
                deltas.append(contrast(f"AB-{arm}-marginal-{lower}-to-{upper}-{suffix}",
                                       by_id[left_id], by_id[right_id], upper - lower))
    margins = {d["id"]: d for d in deltas}
    for arm in others:
        for lower, upper in ((2, 4), (4, 8)):
            for suffix in ("rss_peak_bytes", "post-turn-rss_settled_bytes",
                           "post-close-rss_settled_bytes"):
                name = f"AB-{baseline}-to-{arm}-marginal-{lower}-to-{upper}-{suffix}"
                old = margins.get(f"AB-{baseline}-marginal-{lower}-to-{upper}-{suffix}")
                new = margins.get(f"AB-{arm}-marginal-{lower}-to-{upper}-{suffix}")
                if not old or not new:
                    continue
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
        base_doc = load_output(base_cells, "main")
        run.historical |= base_doc["historical"]
        check_document(base_doc)
        base_by_id = {cell["id"]: cell for cell in base_doc["cells"]}
        for cell in cells:
            if cell["contender"] != baseline:
                continue
            old_id = cell["id"].replace(f"{cell['row']}-{baseline}-",
                                        f"{cell['row']}-973-", 1)
            if old_id in base_by_id:
                deltas.append(contrast(f"instrumentation-{cell['id']}",
                                       base_by_id[old_id], cell))
    document = run.output("ab", cells=cells, deltas=deltas, unavailable=memory.unavailable, rows=table)
    check_document(document)
    return document


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ab-root", type=Path, required=True)
    parser.add_argument("--base-cells", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    document = materialize(args.ab_root, args.base_cells)
    save_output(args.output, document)
    print(f"wrote {len(document['cells'])} A/B cells and {len(document['deltas'])} deltas")


if __name__ == "__main__":
    main()
