#!/usr/bin/env python3
"""Record reproducible release-build identity without storing binaries in E."""

from __future__ import annotations

import argparse
from run_seal import unique
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import time

NAMES = ("haider", "haiderd", "haider-tui")
CENSUS_NAMES = ("HAIDER_RSS_CENSUS_PROMPT_CAP", "HAIDER_RSS_CENSUS_IDLE_EVICT")
BUILD_ENV_NAMES = ("CARGO_TARGET_DIR", "RUSTFLAGS", "CARGO_PROFILE_RELEASE_STRIP",
                   "MACOSX_DEPLOYMENT_TARGET", "CARGO_BUILD_TARGET", "SOURCE_DATE_EPOCH",
                   "RUSTC_WRAPPER")


def digest(path: Path) -> str:
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            sha.update(block)
    return sha.hexdigest()


def run(*argv: str) -> str:
    return subprocess.run(argv, check=True, capture_output=True, text=True).stdout


def capture(args: argparse.Namespace) -> None:
    args.output.parent.mkdir(parents=True, exist_ok=True)
    document = json.loads(args.output.read_text(), object_pairs_hook=unique) if args.output.exists() else {"builds": {}}
    binaries = {}
    for name in NAMES:
        path = args.binary_dir / name
        if not path.is_file():
            raise FileNotFoundError(path)
        text = run("strings", "-a", str(path))
        binaries[name] = {"path": str(path), "sha256": digest(path),
                          "file_bytes": path.stat().st_size,
                          "size_m": run("size", "-m", str(path)),
                          "census_env_names_in_strings": [value for value in CENSUS_NAMES if value in text]}
    if args.stash:
        args.stash.mkdir(parents=True, exist_ok=True)
        for name in NAMES:
            destination = args.stash / name
            shutil.copy2(args.binary_dir / name, destination)
            if digest(destination) != binaries[name]["sha256"]:
                raise RuntimeError(f"stash hash mismatch: {name}")
            binaries[name]["stash_path"] = str(destination)
    build = {"label": args.label, "source_commit": args.source_commit,
             "source_tree": args.source_tree, "features": args.features,
             "cargo_target_dir": os.environ.get("CARGO_TARGET_DIR"),
             "capture_environment": {name: os.environ.get(name) for name in BUILD_ENV_NAMES},
             "build_slot_exports": {"CARGO_BUILD_JOBS": "2", "CARGO_INCREMENTAL": "0"},
             "rustc_version": run("rustc", "--version").strip(),
             "cargo_version": run("cargo", "--version").strip(),
             "build_command": args.build_command, "build_exit_code": args.build_exit_code,
             "captured_epoch": time.time(), "binaries": binaries}
    document["builds"][args.label] = build
    args.output.write_text(json.dumps(document, indent=2) + "\n")
    print(json.dumps({"label": args.label,
                      "sha256": {name: info["sha256"] for name, info in binaries.items()}}))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--label", required=True)
    parser.add_argument("--binary-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--source-commit", required=True)
    parser.add_argument("--source-tree", required=True)
    parser.add_argument("--features", required=True)
    parser.add_argument("--build-command", required=True)
    parser.add_argument("--build-exit-code", type=int, required=True)
    parser.add_argument("--stash", type=Path)
    args = parser.parse_args()
    capture(args)


if __name__ == "__main__":
    main()
