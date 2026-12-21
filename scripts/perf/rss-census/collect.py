#!/usr/bin/env python3
"""Run the requested workloads in a fresh directory, or label an old archive."""

from __future__ import annotations

import argparse
import mmap
import os
from pathlib import Path
import subprocess
import sys

from measure import POLICY, sha256, write_wrappers
from measurements import ARMS, EXPECTED, SIZES, VERSIONS, WIDTHS
from run_seal import Collection, SCHEMA, SEAL, WARNING, read_json

HERE = Path(__file__).resolve().parent


def layouts(arm):
    if arm in ARMS:
        for name in ("warm", "r8"):
            yield name, f"{arm}/{name}/report.json", None, False
        return
    yield "r1", f"r1-{arm}-n5/report.json", None, False
    yield "r2", f"r2-{arm}.json", None, False
    yield "conformance", f"conformance-{arm}-good/report.json", None, False
    for name in ("warm", "r8", "r9", "r11"):
        yield name, f"{name}-{arm}-n5/report.json", None, False
        if name in ("r9", "r11"):
            yield name, f"{name}-{arm}-paired-v2-n5/report.json", None, True
    for size in SIZES:
        yield "tui", f"tui-{arm}-{size}/summary.json", size, False


def archive(root):
    collection = Collection(root, historical=True)
    for arm in (*VERSIONS, *ARMS):
        if arm in ARMS:
            summary = read_json(root / "summary.json")
            sha = summary.get("feature_build_haiderd_sha256") if isinstance(summary, dict) else None
            builds = {"haiderd": sha}
        else:
            idle = read_json(root / f"r1-{arm}-n5/report.json")
            builds = EXPECTED.get(arm) or (idle.get("binary_hashes_before") if isinstance(idle, dict) else {})
        if not isinstance(builds, dict) or not all(isinstance(v, str) for v in builds.values()):
            builds = {}
        for name, relative, size, paired in layouts(arm):
            path = root / relative
            if paired and not path.exists():
                path = root / relative.replace("-v2-", "-")
            if path.exists():
                collection.record(path, name, arm, builds, None, size=size, paired=paired)
    collection.finish()
    print(WARNING)


def command(name, arm, binaries, wrappers, helper, repeats, widths, size):
    daemon, tui = binaries / "haiderd", binaries / "haider-tui"
    common = ["--helper", helper, "--repeats", repeats]
    if name == "r1":
        return [HERE / "measure.py", "idle", "--contender", arm, "--binary-dir", binaries, *common]
    if name == "r2":
        return [HERE.parents[1] / "qa-gate/turn_wall_harness.py", "--one-shot", "--no-phases",
                "--bin-dir", binaries, "--measured", repeats]
    if name == "conformance":
        return [HERE / "conformance_rounds.py", "--executable", wrappers / "haider",
                "--original", binaries / "haider", "--rounds", repeats]
    if name == "warm":
        return [HERE / "warm_settle.py", "--bin-dir", wrappers, "--daemon-binary", daemon, *common]
    if name == "r8":
        return [HERE / "r8_driver.py", "--binary", daemon, *common,
                *[v for w in widths for v in ("--width", w)],
                *[v for k, s in ARMS.get(arm, {}).items() for v in ("--toggle", k, s)]]
    if name == "tui":
        return [HERE.parent / "client-footprint-budget.py", "--haider", wrappers / "haider",
                "--surface", "tui-demo-no-graphics", "--rss-census-sampler",
                "--tui-replay-rows", size, "--runs", repeats, "--diagnostic-allow-missing-vmmap"]
    script = "tui_live_short.py" if name == "r9" else "tui_image.py"
    return [HERE / script, "--bin-dir", wrappers, "--tui-binary", tui, *common]


def collect(args):
    root = args.output.resolve()
    collection = Collection(root)
    failed = False
    sources = dict.fromkeys(ARMS, args.binary_dir) if args.ab else {args.contender: args.binary_dir}
    for arm, directory in args.include:
        if arm in sources or arm not in VERSIONS or args.ab:
            raise SystemExit("expected distinct main contenders")
        sources[arm] = Path(directory)
    pinned = {}
    workloads = set(args.only or (("warm", "r8") if args.ab else SCHEMA))
    required = {"haiderd"}
    if workloads - {"r8"}:
        required.add("haider")
    if workloads & {"r1", "r9", "r11", "tui"}:
        required.add("haider-tui")
    for arm, directory in sources.items():
        binaries = directory.resolve()
        builds = {k: sha256(binaries / k) for k in ("haider", "haiderd", "haider-tui")
                  if (binaries / k).is_file()}
        if arm in EXPECTED and builds != EXPECTED[arm]:
            raise SystemExit("release binary hash mismatch")
        if not required <= builds.keys():
            raise SystemExit(f"missing programs under {binaries}: {sorted(required - builds.keys())}")
        if args.ab and not pinned:
            # The default build omits both environment names and silently ignores the settings.
            with (binaries / "haiderd").open("rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as image:
                if any(image.find(key.encode()) < 0 for key in ARMS[arm]):
                    raise SystemExit("A/B requires an rss-census daemon with both settings")
        pinned[arm] = binaries, builds
    root.mkdir(parents=True, exist_ok=False)
    for arm, (binaries, builds) in pinned.items():
        wrappers = root / "wrappers" / arm
        write_wrappers(wrappers, binaries, {**ARMS.get(arm, {}), "HAIDER_RUN_DAEMON_IDLE_TTL_MS": "180000"})
        for name, relative, size, paired in layouts(arm):
            if args.only and name not in args.only:
                continue
            path = root / relative
            n = 21 if name == "r2" else args.repeats
            argv = command(name, arm, binaries, wrappers, args.helper.resolve(), n, args.width or WIDTHS, size)
            dest = path if name == "r2" else path.parent
            prefix = ["/usr/bin/sandbox-exec", "-f", str(POLICY)] if name == "r2" else []
            done = subprocess.run([*prefix, sys.executable, "-B", *map(str, argv), "--output", str(dest)],
                                  env=dict(os.environ, HAIDER_DISCOVERY_DISABLED="1", HAIDER_RSS_CENSUS_NATIVE_ONLY="1"))
            bad = done.returncode != 0
            ok = collection.record(path, name, arm, builds, n, size=size, paired=paired,
                                   widths=args.width if name == "r8" else None, failed=bad)
            if any(not (binaries / k).is_file() or sha256(binaries / k) != v for k, v in builds.items()):
                collection.plan[-1]["error"] = "program changed during collection"
                failed = True
            failed |= bad or not ok
    collection.finish()
    return int(failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    old = sub.add_parser("seal")
    old.add_argument("--after-the-fact", action="store_true", required=True)
    old.add_argument("--raw", type=Path, required=True)
    new = sub.add_parser("collect")
    new.add_argument("--output", type=Path, required=True)
    new.add_argument("--binary-dir", type=Path, required=True)
    new.add_argument("--helper", type=Path, required=True)
    new.add_argument("--contender", choices=VERSIONS, default="973")
    new.add_argument("--include", nargs=2, action="append", default=[], metavar=("CONTENDER", "DIR"))
    new.add_argument("--only", choices=SCHEMA, action="append")
    new.add_argument("--repeats", type=int, default=5)
    new.add_argument("--width", choices=WIDTHS, type=int, action="append")
    new.add_argument("--ab", action="store_true")
    args = parser.parse_args()
    if args.action == "seal":
        if (args.raw / SEAL).exists():
            parser.error("run already sealed")
        return archive(args.raw.resolve())
    if not 1 <= args.repeats <= 10000 or (args.ab and args.repeats < 5):
        parser.error("invalid repetition count (A/B requires at least five)")
    if args.ab and args.only and not set(args.only) <= {"warm", "r8"}:
        parser.error("A/B has only warm and r8 workloads")
    if args.width and len(set(args.width)) != len(args.width):
        parser.error("repeated width")
    return collect(args)


if __name__ == "__main__":
    raise SystemExit(main())
