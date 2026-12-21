#!/usr/bin/env python3
"""Reconcile every feature-only A/B memory cell and its measured contrasts."""

from __future__ import annotations

import argparse
from pathlib import Path

from materialize import Memory, contrast, slopes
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
    margins = {arm: slopes(by_id, arm, ab=True) for arm in ARMS}
    for group in margins.values():
        deltas.extend(group.values())
    for arm in others:
        for key, new in margins[arm].items():
            if key in margins[baseline]:
                deltas.append(contrast(f"AB-{baseline}-to-{arm}-{key}", margins[baseline][key], new))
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
