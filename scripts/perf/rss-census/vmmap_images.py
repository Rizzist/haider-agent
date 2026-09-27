#!/usr/bin/env python3
"""Extract non-additive image resident counters from a real vmmap -w result."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re

BRACKET = re.compile(r"^([^\s]+)\s+[^\[]+\[\s*([^\s]+)\s+([^\s]+)\s+[^]]+\].*?(/\S+)$")
UNITS = {"K": 1024, "M": 1024 * 1024, "G": 1024 * 1024 * 1024}


def parse_size(value: str) -> int:
    if value[-1] in UNITS:
        return int(round(float(value[:-1]) * UNITS[value[-1]]))
    return int(value)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    snapshot = json.loads(args.snapshot.read_text())
    vmmap = snapshot["vmmap_full_command"]
    if vmmap.get("exit_code") != 0:
        raise RuntimeError(f"vmmap failed: {vmmap.get('stderr')}")
    binary = str(snapshot["binary"])
    rows = []
    for line in vmmap["stdout"].splitlines():
        match = BRACKET.match(line)
        if not match:
            continue
        section, virtual, resident, path = match.groups()
        if not (path == binary or ".framework/" in path or path.endswith(".dylib")):
            continue
        rows.append({"section": section, "path": path,
                     "virtual_bytes_rounded": parse_size(virtual),
                     "resident_bytes_rounded": parse_size(resident)})
    own_text = sum(row["resident_bytes_rounded"] for row in rows
                   if row["path"] == binary and row["section"] == "__TEXT")
    selected = [row for row in rows if any(name in row["path"] for name in (
        "/CoreGraphics.framework/", "/ApplicationServices.framework/"))]
    gui_added = [row for row in rows if any(name in row["path"] for name in (
        "/AppKit.framework/", "/Foundation.framework/", "/libobjc."))]
    summary = {"schema": "rss-census-vmmap-images-v1", "source": str(args.snapshot),
               "warning": "vmmap mapped-image RSDNT can count shared-cache pages also present in other processes; these values overlap RSS and footprint and are non-additive",
               "binary": binary, "vmmap_exit_code": vmmap["exit_code"],
               "own_text_resident_bytes_rounded": own_text,
               "graphics_applicationservices_resident_bytes_rounded": sum(
                   row["resident_bytes_rounded"] for row in selected),
               "graphics_applicationservices_rows": selected,
               "appkit_foundation_objc_resident_bytes_rounded": sum(
                   row["resident_bytes_rounded"] for row in gui_added),
               "appkit_foundation_objc_rows": gui_added,
               "all_image_rows": rows}
    args.output.write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({key: summary[key] for key in (
        "own_text_resident_bytes_rounded", "graphics_applicationservices_resident_bytes_rounded",
        "vmmap_exit_code")}))


if __name__ == "__main__":
    main()
