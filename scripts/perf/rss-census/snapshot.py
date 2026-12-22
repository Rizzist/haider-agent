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
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from m1_regions import parse_region_lines  # noqa: E402
from time_units import CPU_KEYS, time_record  # noqa: E402

MIB = 1 << 20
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


def parse_regions(raw: str, own_binary: Path, expected_pid: int | None = None) -> dict:
    lines = raw.splitlines()
    header, error = parse_region_lines(lines, expected_pid)
    if error:
        raise ValueError(error)
    # Retain metadata even when incomplete. Only an old untagged header
    # can use the historical timebase sidecar.
    for key in (*CPU_KEYS, "capture_wall_ns"):
        prefix = "capture_wall" if key == "capture_wall_ns" else "cpu"
        unit, source = header.get(f"{prefix}_unit"), header.get(f"{prefix}_source")
        if key in header and unit and source:
            header.setdefault("time_fields", {})[key] = time_record(
                unit, source, **{name: header[name] for name in
                                ("mach_timebase_numer", "mach_timebase_denom") if name in header})
    fields = lines[1].split("\t")
    values = {key: 0 for key in (
        "image_text", "other_images", "malloc", "stacks", "sqlite_shm", "other_regions"
    )}
    private = {key: 0 for key in values}
    tags = {str(tag): 0 for tag in sorted(MALLOC_TAGS | {30})}
    framework_images: dict[str, int] = {}
    count = 0
    for line in lines[2:-1]:
        parts = line.split("\t", len(fields) - 1)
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


def snapshot(helper: Path, pid: int, binary: Path, output: Path, diagnostics: bool) -> dict:
    output.parent.mkdir(parents=True, exist_ok=True)
    argv = [str(helper), str(pid)]
    start_load = os.getloadavg()[0]
    done = subprocess.run(argv, capture_output=True, text=True, timeout=20)
    captured_ns = time.monotonic_ns()
    raw_path = output.with_suffix(".regions.tsv")
    raw_path.write_text(done.stdout)
    result = {"schema": "rss-census-snapshot-v1", "captured_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
              "argv": argv, "binary": str(binary), "pid": pid,
              "load_1m_start": start_load, "load_1m_end": os.getloadavg()[0],
              "exit_code": done.returncode, "stderr": done.stderr,
              "regions_path": str(raw_path)}
    if done.returncode:
        raise RuntimeError(f"region capture failed: {done.stderr}")
    result.update(parse_regions(done.stdout, binary, pid), capture_monotonic_ns=captured_ns)
    if diagnostics:
        result["footprint_command"] = run_optional(["/usr/bin/footprint", "-p", str(pid)])
        result["vmmap_command"] = run_optional(["/usr/bin/vmmap", "--summary", str(pid)])
        result["vmmap_full_command"] = run_optional(["/usr/bin/vmmap", "-w", str(pid)])
    output.write_text(json.dumps(result, indent=2) + "\n")
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--diagnostics", action="store_true")
    args = parser.parse_args()
    result = snapshot(**vars(args))
    print(json.dumps({k: result.get(k) for k in ("pid", "exit_code", "rusage_v6", "region_residual_to_rss_bytes")}))


if __name__ == "__main__":
    main()
