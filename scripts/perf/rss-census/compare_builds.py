#!/usr/bin/env python3
"""Compare BASE and lane-default Mach-O sizes and census env strings."""

from __future__ import annotations

import argparse
from run_seal import unique
import json
import re
from pathlib import Path


def sections(output: str) -> dict[str, int]:
    parsed: dict[str, int] = {}
    segment = ""
    for line in output.splitlines():
        match = re.match(r"Segment (\S+): (\d+)", line)
        if match:
            segment = match.group(1)
            parsed[f"segment/{segment}"] = int(match.group(2))
            continue
        match = re.match(r"\s+Section (\S+): (\d+)", line)
        if match:
            parsed[f"section/{segment}/{match.group(1)}"] = int(match.group(2))
            continue
        match = re.match(r"\s+total (\d+)", line)
        if match:
            parsed[f"section-total/{segment}"] = int(match.group(1))
    if not parsed:
        raise ValueError("size -m output has no segments")
    return parsed


def compare(document: dict) -> dict:
    base = document["builds"]["base"]["binaries"]
    default = document["builds"]["tip-default"]["binaries"]
    result = {"schema": "rss-census-default-size-compare-v1", "binaries": {}}
    for name in ("haider", "haiderd", "haider-tui"):
        before = sections(base[name]["size_m"])
        after = sections(default[name]["size_m"])
        differences = {key: {"base": before.get(key), "tip_default": after.get(key),
                             "delta_bytes": after.get(key, 0) - before.get(key, 0)}
                       for key in sorted(before.keys() | after.keys())
                       if before.get(key) != after.get(key)}
        result["binaries"][name] = {
            "section_sizes_equal": not differences,
            "differences": differences,
            "base_census_env_names": base[name]["census_env_names_in_strings"],
            "tip_default_census_env_names": default[name]["census_env_names_in_strings"],
            "census_env_names_absent": not base[name]["census_env_names_in_strings"]
            and not default[name]["census_env_names_in_strings"],
        }
    result["zero_overhead_proof_passed"] = all(
        row["section_sizes_equal"] and row["census_env_names_absent"]
        for row in result["binaries"].values())
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--identity", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = compare(json.loads(args.identity.read_text(), object_pairs_hook=unique))
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))
    return 0 if result["zero_overhead_proof_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
