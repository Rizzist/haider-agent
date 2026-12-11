#!/usr/bin/env python3
"""Run isolated Darwin RSS-census probes against a hash-checked binary pair.

The ``idle`` mode covers R1. All product launches go through sandbox-exec;
the spawned daemon inherits the sandbox from the CLI launcher. The disposable
profile lives under a short /tmp path to leave room for Unix sockets.
"""

from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
from turnperf_support import ThrowawayProfile  # noqa: E402
from time_units import mach_timebase, time_record  # noqa: E402

POLICY = Path("/Users/rizzist/Developer/haiderharness/state/evidence/973-accounts-ux/10-verify3-opus/loopback-only.sb")
SLOTS = Path("/Users/rizzist/Developer/haiderharness/state/build-slots")
RUSAGE_INFO_V6 = 6
SAMPLE_SECONDS = 0.002


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def median_mad(values: list[int]) -> dict[str, int]:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


def slot_state() -> dict:
    state = {"slots": {}, "queue_live": 0}
    for number in (1, 2):
        directory = SLOTS / f"slot-{number}"
        try:
            pid = int((directory / "pid").read_text())
            label = (directory / "label").read_text().strip()
            os.kill(pid, 0)
            state["slots"][str(number)] = {"pid": pid, "label": label, "live": True}
        except (FileNotFoundError, ValueError, ProcessLookupError, PermissionError):
            state["slots"][str(number)] = {"live": False}
    for ticket in (SLOTS / "queue").glob("*"):
        try:
            os.kill(int(ticket.name.rsplit("-", 1)[1]), 0)
            state["queue_live"] += 1
        except (ValueError, ProcessLookupError, PermissionError):
            pass
    return state


class Sampler:
    def __init__(self, pid: int, companion_pid: int | None = None) -> None:
        self.pid = pid
        self.companion_pid = companion_pid
        self.done = threading.Event()
        self.samples: list[dict] = []
        self.lib = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
        self.lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
        self.lib.proc_pid_rusage.restype = ctypes.c_int
        timebase = mach_timebase()
        self.time_fields = {
            "monotonic_ns": time_record("nanoseconds", "time.monotonic_ns"),
            "cpu_mach_ticks": time_record(
                "mach_ticks", "proc_pid_rusage(RUSAGE_INFO_V6).ri_user_time + ri_system_time", **timebase
            ),
        }
        if companion_pid is not None:
            self.time_fields.update(
                companion_cpu_mach_ticks=time_record(
                    "mach_ticks", "companion proc_pid_rusage(RUSAGE_INFO_V6).ri_user_time + ri_system_time", **timebase
                ),
                pair_read_span_ns=time_record("nanoseconds", "time.monotonic_ns delta across both process reads"),
            )
        self.thread = threading.Thread(target=self._loop, name="rss-census-sampler")

    def _loop(self) -> None:
        while not self.done.is_set():
            # v6 is larger than v0, but its first ten fields retain their v0
            # offsets. The generously sized buffer avoids an undersized write.
            usage = ctypes.create_string_buffer(1024)
            if self.lib.proc_pid_rusage(self.pid, RUSAGE_INFO_V6, usage) == 0:
                fields = (ctypes.c_uint64 * 10).from_buffer(usage, 16)
                sample = {"time_fields": self.time_fields, "monotonic_ns": time.monotonic_ns(),
                          "rss_bytes": int(fields[6]),
                          "footprint_bytes": int(fields[7]),
                          "cpu_mach_ticks": int(fields[0] + fields[1])}
                if self.companion_pid is not None:
                    companion = ctypes.create_string_buffer(1024)
                    if self.lib.proc_pid_rusage(self.companion_pid, RUSAGE_INFO_V6, companion) != 0:
                        # A missing process must not become a zero-valued combined sample.
                        self.done.wait(SAMPLE_SECONDS)
                        continue
                    companion_fields = (ctypes.c_uint64 * 10).from_buffer(companion, 16)
                    sample.update(
                        companion_pid=self.companion_pid,
                        companion_rss_bytes=int(companion_fields[6]),
                        companion_footprint_bytes=int(companion_fields[7]),
                        companion_cpu_mach_ticks=int(companion_fields[0] + companion_fields[1]),
                        combined_rss_bytes=int(fields[6] + companion_fields[6]),
                        combined_footprint_bytes=int(fields[7] + companion_fields[7]),
                        pair_read_span_ns=time.monotonic_ns() - sample["monotonic_ns"],
                    )
                self.samples.append(sample)
            self.done.wait(SAMPLE_SECONDS)

    def __enter__(self) -> "Sampler":
        self.thread.start()
        return self

    def __exit__(self, *_args: object) -> None:
        self.done.set()
        self.thread.join(timeout=2)


def write_wrappers(directory: Path, binary_dir: Path, toggles: dict[str, str]) -> dict:
    directory.mkdir(parents=True, exist_ok=True)
    record = {}
    for name in ("haider", "haiderd", "haider-tui"):
        source = binary_dir / name
        if not source.is_file():
            continue
        # Environment assignments are fixed key/value literals parsed from
        # argparse, never a shell expansion of user-provided content.
        env_prefix = " ".join(f"{key}={value}" for key, value in sorted(toggles.items()))
        command = f'exec /usr/bin/sandbox-exec -f "{POLICY}" "{source}" "$@"'
        script = "#!/bin/sh\n" + (f"export {env_prefix}\n" if env_prefix else "") + command + "\n"
        wrapper = directory / name
        wrapper.write_text(script)
        wrapper.chmod(0o700)
        record[name] = {"wrapper": str(wrapper), "source": str(source),
                        "source_sha256": sha256(source), "sandbox_argv":
                        ["/usr/bin/sandbox-exec", "-f", str(POLICY), str(source), "<args>"]}
    return record


def snapshot(helper: Path, pid: int, binary: Path, output: Path, diagnostics: bool) -> dict:
    argv = [sys.executable, str(HERE / "snapshot.py"), "--pid", str(pid),
            "--binary", str(binary), "--helper", str(helper), "--output", str(output)]
    if diagnostics:
        argv.append("--diagnostics")
    done = subprocess.run(argv, text=True, capture_output=True, timeout=80)
    if done.returncode:
        raise RuntimeError(f"snapshot {output} failed {done.returncode}: {done.stderr}")
    return json.loads(output.read_text())


def idle(args: argparse.Namespace) -> None:
    binary_dir = args.binary_dir.resolve()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    hashes_before = {name: sha256(binary_dir / name) for name in ("haider", "haiderd", "haider-tui")}
    if args.expected_haiderd_sha256 and hashes_before["haiderd"] != args.expected_haiderd_sha256:
        raise RuntimeError("haiderd hash differs from the expected release/build")
    wrappers = write_wrappers(output / "wrappers", binary_dir, {})
    rows = []
    for repeat in range(args.repeats):
        root = Path(tempfile.mkdtemp(prefix="rc.", dir="/tmp"))
        profile = ThrowawayProfile(output / "wrappers", "http://127.0.0.1:9", root=root)
        pid = None
        row = {"repeat": repeat + 1, "root": str(root), "load_1m_start": os.getloadavg()[0],
               "slot_state_start": slot_state(),
               "launch_argv": [str(profile.haider), "--ready"], "sandbox": wrappers,
               "snapshots": {}}
        try:
            started = time.monotonic()
            profile.ready()
            pid, _, status = profile.status()
            row["pid"] = pid
            row["status"] = status
            with Sampler(pid) as samples:
                for seconds in (2, 10):
                    delay = started + seconds - time.monotonic()
                    if delay > 0:
                        time.sleep(delay)
                    snap = snapshot(args.helper, pid, binary_dir / "haiderd",
                                    output / f"idle-{repeat+1}-{seconds}s.json",
                                    args.diagnostics and repeat == 0 and seconds == 2)
                    row["snapshots"][f"{seconds}s"] = snap
            row["samples"] = samples.samples
            if not samples.samples:
                raise RuntimeError("no 2 ms RSS samples")
            row["sampled_peak_rss_bytes"] = max(s["rss_bytes"] for s in samples.samples)
            row["sampled_peak_footprint_bytes"] = max(s["footprint_bytes"] for s in samples.samples)
        finally:
            row["load_1m_end"] = os.getloadavg()[0]
            row["slot_state_end"] = slot_state()
            try:
                profile.dispose(observed_pid=pid)
                row["cleanup"] = "exact_profile_stopped"
            except Exception as error:
                row["cleanup"] = f"FAILED: {error}"
                rows.append(row)
                raise
            rows.append(row)
            (output / "runs.json").write_text(json.dumps(rows, indent=2) + "\n")
    hashes_after = {name: sha256(binary_dir / name) for name in hashes_before}
    report = {"schema": "rss-census-idle-v1", "contender": args.contender,
              "binary_dir": str(binary_dir), "binary_hashes_before": hashes_before,
              "binary_hashes_after": hashes_after, "hashes_unchanged": hashes_before == hashes_after,
              "sampler_cadence_ms": SAMPLE_SECONDS * 1000, "repeats": args.repeats,
              "rss_peak": median_mad([r["sampled_peak_rss_bytes"] for r in rows]),
              "rss_settled_10s": median_mad([r["snapshots"]["10s"]["rusage_v6"]["rss_bytes"] for r in rows]),
              "footprint_10s": median_mad([r["snapshots"]["10s"]["rusage_v6"]["footprint_bytes"] for r in rows]),
              "runs": rows}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({k: report[k] for k in ("contender", "hashes_unchanged", "rss_peak", "rss_settled_10s", "footprint_10s")}))
    if not report["hashes_unchanged"]:
        raise RuntimeError("binary hashes changed during measurement")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="mode", required=True)
    idle_parser = sub.add_parser("idle")
    idle_parser.add_argument("--contender", required=True)
    idle_parser.add_argument("--binary-dir", type=Path, required=True)
    idle_parser.add_argument("--helper", type=Path, required=True)
    idle_parser.add_argument("--output", type=Path, required=True)
    idle_parser.add_argument("--expected-haiderd-sha256")
    idle_parser.add_argument("--repeats", type=int, default=5)
    idle_parser.add_argument("--diagnostics", action="store_true")
    args = parser.parse_args()
    if args.mode == "idle":
        idle(args)


if __name__ == "__main__":
    main()
