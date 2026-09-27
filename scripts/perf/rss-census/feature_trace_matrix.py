#!/usr/bin/env python3
"""Run one separate retention diagnostic for each feature-only A/B arm."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

from measure import write_wrappers

HERE = Path(__file__).resolve().parent


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(argv: list[str], log: Path) -> dict:
    done = subprocess.run(argv, capture_output=True, text=True)
    log.write_text(done.stdout + "\n--- stderr ---\n" + done.stderr)
    result = {"argv": argv, "exit_code": done.returncode, "log": str(log)}
    if done.returncode:
        raise RuntimeError(f"{argv[1]} exited {done.returncode}; see {log}")
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary-dir", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.binary_dir = args.binary_dir.resolve()
    args.helper = args.helper.resolve()
    args.scratch = args.scratch.resolve()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    before = digest(args.binary_dir / "haiderd")
    document = {"schema": "rss-census-feature-trace-matrix-v1", "binary_sha256_before": before,
                "diagnostic_only": True, "arms": {}}
    for cap in (16, 8):
        for idle_evict in (0, 1):
            label = f"cap{cap}-{'evict' if idle_evict else 'retain'}"
            output = args.output / label
            output.mkdir(parents=True, exist_ok=True)
            toggles = {"HAIDER_RSS_CENSUS_PROMPT_CAP": str(cap),
                       "HAIDER_RSS_CENSUS_IDLE_EVICT": str(idle_evict),
                       "HAIDER_DAEMON_RETENTION_TRACE": "1",
                       "HAIDER_RUN_DAEMON_IDLE_TTL_MS": "180000"}
            wrappers = write_wrappers(args.scratch / label / "wrappers", args.binary_dir, toggles)
            warm = output / "warm"
            warm.mkdir(exist_ok=True)
            commands = [run([sys.executable, str(HERE / "warm_settle.py"),
                             "--bin-dir", str(args.scratch / label / "wrappers"),
                             "--daemon-binary", str(args.binary_dir / "haiderd"),
                             "--helper", str(args.helper), "--output", str(warm),
                             "--repeats", "1"], output / "warm-driver.log")]
            trace_log = warm / "daemon-1-daemon.log"
            if not trace_log.exists():
                raise FileNotFoundError(trace_log)
            parsed = output / "retention-parsed.json"
            commands.append(run([sys.executable, str(HERE / "parse_retention.py"),
                                 "--log", str(trace_log), "--output", str(parsed)],
                                output / "parse.log"))
            summary = output / "retention-feature-summary.json"
            commands.append(run([sys.executable, str(HERE / "feature_trace_summary.py"),
                                 "--trace-summary", str(parsed), "--output", str(summary)],
                                output / "summarize.log"))
            r8 = output / "r8"
            r8.mkdir(exist_ok=True)
            commands.append(run([sys.executable, str(HERE / "r8_driver.py"),
                                 "--binary", str(args.binary_dir / "haiderd"),
                                 "--helper", str(args.helper), "--output", str(r8),
                                 "--repeats", "1", "--width", "4", "--width", "8",
                                 "--diagnostics", "--toggle", "HAIDER_RSS_CENSUS_PROMPT_CAP", str(cap),
                                 "--toggle", "HAIDER_RSS_CENSUS_IDLE_EVICT", str(idle_evict),
                                 "--toggle", "HAIDER_DAEMON_RETENTION_TRACE", "1"],
                                output / "r8-driver.log"))
            r8_traces = {}
            for width in (4, 8):
                label_width = f"r8-w{width}-n1"
                parsed_width = output / f"{label_width}-retention-parsed.json"
                commands.append(run([sys.executable, str(HERE / "parse_retention.py"),
                                     "--log", str(r8 / f"{label_width}.daemon.log"),
                                     "--output", str(parsed_width)],
                                    output / f"{label_width}-parse.log"))
                summary_width = output / f"{label_width}-retention-feature-summary.json"
                commands.append(run([sys.executable, str(HERE / "feature_trace_summary.py"),
                                     "--trace-summary", str(parsed_width),
                                     "--output", str(summary_width)],
                                    output / f"{label_width}-summarize.log"))
                r8_traces[str(width)] = json.loads(summary_width.read_text())
            document["arms"][label] = {"toggles": toggles, "wrappers": wrappers,
                                       "commands": commands,
                                       "trace": json.loads(summary.read_text()),
                                       "r8_trace_diagnostic": r8_traces}
            (args.output / "summary.json").write_text(json.dumps(document, indent=2) + "\n")
            print(f"completed traced diagnostic {label}", flush=True)
    after = digest(args.binary_dir / "haiderd")
    document["binary_sha256_after"] = after
    document["hashes_unchanged"] = before == after
    (args.output / "summary.json").write_text(json.dumps(document, indent=2) + "\n")
    if before != after:
        raise RuntimeError("feature haiderd hash changed during traced diagnostics")


if __name__ == "__main__":
    main()
