#!/usr/bin/env python3
"""Measure the exec-idle cost of the release images' framework sets."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import statistics
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
POLICY = Path("/Users/rizzist/Developer/haiderharness/state/evidence/973-accounts-ux/10-verify3-opus/loopback-only.sb")
DAEMON = ["CoreGraphics", "ApplicationServices", "CoreFoundation",
          "SystemConfiguration", "Security"]
TUI = ["AppKit", "Foundation", "CoreGraphics", "CoreFoundation", "AudioUnit",
       "CoreAudio", "SystemConfiguration", "Security"]
def direct_link_set(binary: Path) -> tuple[list[str], list[str], str]:
    output = subprocess.run(["otool", "-L", str(binary)], check=True,
                            capture_output=True, text=True).stdout
    frameworks: list[str] = []
    libraries: list[str] = []
    for line in output.splitlines()[1:]:
        match = re.search(r"/([^/]+)\.framework/", line)
        if match:
            frameworks.append(match.group(1))
        elif "/usr/lib/libiconv." in line:
            libraries.append("iconv")
        elif "/usr/lib/libobjc." in line:
            libraries.append("objc")
        elif "/usr/lib/libSystem." in line:
            pass  # The plain C probe already links libSystem.
        else:
            raise ValueError(f"unrecognized direct library in {binary}: {line}")
    if not frameworks:
        raise ValueError(f"no direct frameworks in {binary}")
    return frameworks, libraries, output


def measure_one(binary: Path, helper: Path, output: Path, repeat: int) -> dict:
    argv = ["/usr/bin/sandbox-exec", "-f", str(POLICY), str(binary)]
    started_load = os.getloadavg()[0]
    process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.PIPE, start_new_session=True)
    try:
        time.sleep(2)
        if process.poll() is not None:
            raise RuntimeError(f"probe exited early: {process.returncode}")
        path = output / f"{binary.name}-{repeat}.json"
        command = [sys.executable, str(HERE / "snapshot.py"), "--pid", str(process.pid),
                   "--binary", str(binary), "--helper", str(helper), "--output", str(path)]
        done = subprocess.run(command, capture_output=True, text=True, timeout=25)
        if done.returncode:
            raise RuntimeError(f"snapshot {binary.name} failed: {done.stderr}")
        snapshot = json.loads(path.read_text())
        return {"argv": argv, "pid": process.pid, "snapshot": snapshot,
                "load_1m_start": started_load, "load_1m_end": os.getloadavg()[0]}
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGTERM)
        process.communicate(timeout=5)


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--daemon-binary", type=Path,
                        help="derive the exact direct framework/dylib set from otool -L")
    parser.add_argument("--tui-binary", type=Path,
                        help="derive the exact direct TUI set from otool -L")
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    args.output.mkdir(parents=True, exist_ok=True)
    samples = {}
    daemon_frameworks, daemon_libraries, daemon_otool = (
        direct_link_set(args.daemon_binary) if args.daemon_binary else
        (DAEMON, ["iconv"], None))
    tui_frameworks, tui_libraries, tui_otool = (
        direct_link_set(args.tui_binary) if args.tui_binary else
        (TUI, ["iconv", "objc"], None))
    sets = {"plain": ([], []),
            "daemon_full": (daemon_frameworks, daemon_libraries),
            "daemon_without_graphics": (
                [name for name in daemon_frameworks
                 if name not in {"CoreGraphics", "ApplicationServices"}],
                daemon_libraries),
            "tui": (tui_frameworks, tui_libraries)}
    try:
        for name, (frameworks, libraries) in sets.items():
            binary = args.scratch / f"framework-{name}"
            argv = ["clang", "-O2", str(HERE / "framework-pause.c")]
            for framework in frameworks:
                argv.append(f"-Wl,-needed_framework,{framework}")
            for library in libraries:
                argv.append(f"-l{library}")
            argv.extend(["-o", str(binary)])
            compiled = subprocess.run(argv, capture_output=True, text=True)
            if compiled.returncode:
                raise RuntimeError(f"framework compile failed: {argv}: {compiled.stderr}")
            linked = subprocess.run(["otool", "-L", str(binary)], capture_output=True, text=True,
                                    check=True)
            digest = hashlib.sha256(binary.read_bytes()).hexdigest()
            rows = [measure_one(binary, args.helper, args.output, index + 1)
                    for index in range(args.repeats)]
            rss = [r["snapshot"]["rusage_v6"]["rss_bytes"] for r in rows]
            footprint = [r["snapshot"]["rusage_v6"]["footprint_bytes"] for r in rows]
            samples[name] = {"compile_argv": argv, "binary_sha256": digest,
                             "requested_direct_frameworks": frameworks,
                             "requested_direct_libraries": libraries,
                             "otool_L": linked.stdout, "rss_bytes": median_mad(rss),
                             "footprint_bytes": median_mad(footprint), "runs": rows}
            (args.output / "framework-report.json").write_text(json.dumps(samples, indent=2) + "\n")
        plain = samples["plain"]
        for name in ("daemon_full", "daemon_without_graphics", "tui"):
            samples[name]["delta_from_plain_rss_bytes"] = (
                samples[name]["rss_bytes"]["median"] - plain["rss_bytes"]["median"])
            samples[name]["delta_from_plain_footprint_bytes"] = (
                samples[name]["footprint_bytes"]["median"] - plain["footprint_bytes"]["median"])
        samples["daemon_graphics_delta_rss_bytes"] = (
            samples["daemon_full"]["rss_bytes"]["median"]
            - samples["daemon_without_graphics"]["rss_bytes"]["median"])
        samples["target_otool_L"] = {"daemon": daemon_otool, "tui": tui_otool}
        (args.output / "framework-report.json").write_text(json.dumps(samples, indent=2) + "\n")
        print(json.dumps({name: {"rss": value["rss_bytes"], "footprint": value["footprint_bytes"]}
                          for name, value in samples.items()
                          if isinstance(value, dict) and "rss_bytes" in value}))
    finally:
        for name in sets:
            (args.scratch / f"framework-{name}").unlink(missing_ok=True)


if __name__ == "__main__":
    main()
