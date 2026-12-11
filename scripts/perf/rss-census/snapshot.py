#!/usr/bin/env python3
"""Snapshot one exact Darwin PID using libproc without a task port.

Raw region TSV is saved beside the JSON. RSS regions and private pages are
different accounting views; this tool never sums them together.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import re
import subprocess

from time_units import time_record

MIB = 1 << 20
HEADER = re.compile(r"([a-z_]+)=([0-9]+)")
MALLOC_TAGS = {1, 2, 3, 7}
IMAGE_SUFFIXES = (".dylib", ".so", ".framework", "/dyld")


def classify(row: dict[str, str], own_binary: Path) -> str:
    path = row["path"]
    tag = int(row["user_tag"])
    if path.endswith("-shm") or path.endswith(".sqlite-shm"):
        return "sqlite_shm"
    if tag == 30:
        return "stacks"
    if tag in MALLOC_TAGS:
        return "malloc"
    if path and os.path.realpath(path) == os.path.realpath(own_binary):
        return "image_text" if int(row["protection"]) & 4 else "other_images"
    if path and (path.endswith(IMAGE_SUFFIXES) or ".framework/" in path
                 or path.startswith("/usr/lib/") or path.startswith("/System/Library/")):
        return "other_images"
    return "other_regions"


def parse_regions(raw: str, own_binary: Path) -> dict:
    lines = raw.splitlines()
    if len(lines) < 3 or not lines[0].startswith("# pid="):
        raise ValueError("region helper did not provide a complete header and rows")
    header = {key: int(value) for key, value in HEADER.findall(lines[0])}
    metadata = dict(re.findall(r"([a-z_]+)=([^\s]+)", lines[0]))
    # Old helpers used the same field names for raw ticks. Only the helper's
    # explicit unit/source record establishes what these numbers mean.
    header["time_fields"] = {}
    for key in ("user_cpu_ns", "system_cpu_ns", "capture_wall_ns"):
        prefix = "capture_wall" if key == "capture_wall_ns" else "cpu"
        if f"{prefix}_unit" in metadata and f"{prefix}_source" in metadata:
            header["time_fields"][key] = time_record(
                metadata[f"{prefix}_unit"], metadata[f"{prefix}_source"],
                **{name: header[name] for name in ("mach_timebase_numer", "mach_timebase_denom") if name in header}
            )
    fields = lines[1].split("\t")
    if fields[:3] != ["address", "size_bytes", "resident_bytes"]:
        raise ValueError("region helper field schema changed")
    values = {key: 0 for key in (
        "image_text", "other_images", "malloc", "stacks", "sqlite_shm", "other_regions"
    )}
    private = {key: 0 for key in values}
    tags = {str(tag): 0 for tag in sorted(MALLOC_TAGS | {30})}
    framework_images: dict[str, int] = {}
    count = 0
    for line in lines[2:]:
        parts = line.split("\t", len(fields) - 1)
        if len(parts) != len(fields):
            raise ValueError(f"malformed region row {count}")
        row = dict(zip(fields, parts))
        category = classify(row, own_binary)
        resident = int(row["resident_bytes"])
        values[category] += resident
        private[category] += int(row["private_resident_bytes"])
        tag = row["user_tag"]
        if tag in tags:
            tags[tag] += resident
        if ".framework/" in row["path"]:
            framework = row["path"].split(".framework/")[0].rsplit("/", 1)[-1]
            framework_images[framework] = framework_images.get(framework, 0) + resident
        count += 1
    if count == 0:
        raise ValueError("empty region list")
    return {"rusage_v6": header, "region_count": count,
            "resident_components_bytes": values, "private_components_bytes": private,
            "malloc_tags_resident_bytes": tags,
            "framework_images_resident_bytes": framework_images,
            "region_resident_sum_bytes": sum(values.values()),
            "region_residual_to_rss_bytes": header["rss_bytes"] - sum(values.values()),
            "private_residual_to_footprint_bytes": header["footprint_bytes"] - sum(private.values()),
            "rss_minus_footprint_bytes": header["rss_bytes"] - header["footprint_bytes"]}


def run_optional(argv: list[str], timeout: int = 20) -> dict:
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
        return {"argv": argv, "exit_code": done.returncode,
                "stdout": done.stdout, "stderr": done.stderr}
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"argv": argv, "error": str(error)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--diagnostics", action="store_true")
    args = parser.parse_args()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    argv = [str(args.helper), str(args.pid)]
    start_load = os.getloadavg()[0]
    done = subprocess.run(argv, capture_output=True, text=True, timeout=20)
    raw_path = args.output.with_suffix(".regions.tsv")
    raw_path.write_text(done.stdout)
    result = {"schema": "rss-census-snapshot-v1", "captured_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
              "argv": argv, "binary": str(args.binary), "pid": args.pid,
              "load_1m_start": start_load, "load_1m_end": os.getloadavg()[0],
              "exit_code": done.returncode, "stderr": done.stderr,
              "regions_path": str(raw_path)}
    if done.returncode == 0:
        result.update(parse_regions(done.stdout, args.binary))
    if args.diagnostics:
        result["footprint_command"] = run_optional(["/usr/bin/footprint", "-p", str(args.pid)])
        result["vmmap_command"] = run_optional(["/usr/bin/vmmap", "--summary", str(args.pid)])
        result["vmmap_full_command"] = run_optional(["/usr/bin/vmmap", "-w", str(args.pid)])
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps({k: result.get(k) for k in ("pid", "exit_code", "rusage_v6", "region_residual_to_rss_bytes")}))
    if done.returncode:
        raise SystemExit(done.returncode)


if __name__ == "__main__":
    main()
