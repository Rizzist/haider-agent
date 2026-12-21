#!/usr/bin/env python3
"""Run isolated Darwin RSS-census probes against a hash-checked binary pair.

The ``idle`` mode covers R1. All product launches go through sandbox-exec;
the spawned daemon inherits the sandbox from the CLI launcher. The disposable
profile lives under a short /tmp path to leave room for Unix sockets.
"""

from __future__ import annotations

from run_seal import SCHEMA

import argparse
import ctypes
from functools import cache
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
from turnperf_support import ThrowawayProfile  # noqa: E402
from snapshot import snapshot
from measurements import checkpoint
from time_units import mach_timebase, time_record, median_mad  # noqa: E402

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


@cache
def pidpath():
    read = ctypes.CDLL("/usr/lib/libproc.dylib").proc_pidpath
    read.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
    read.restype = ctypes.c_int
    return read


def program_path(pid):
    buffer = ctypes.create_string_buffer(4096)
    return os.fsdecode(buffer.value) if pidpath()(pid, buffer, len(buffer)) > 0 else None


def program_read(pid, read, sample, prefix=""):
    """An exec can change the program without changing the PID or start tick."""
    before = program_path(pid)
    value = read(pid)
    after = program_path(pid)
    sample[prefix + "pid"] = pid
    sample[prefix + "program_before"] = before
    sample[prefix + "program_after"] = after
    return value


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

    def _usage(self, pid):
        # The first ten fields of v6 retain their v0 offsets.
        usage = ctypes.create_string_buffer(1024)
        if self.lib.proc_pid_rusage(pid, RUSAGE_INFO_V6, usage) == 0:
            return (ctypes.c_uint64 * 10).from_buffer(usage, 16)

    def _loop(self) -> None:
        while not self.done.is_set():
            sample = {"pid": self.pid, "time_fields": self.time_fields}
            fields = (self._usage(self.pid) if self.companion_pid is None else
                      program_read(self.pid, self._usage, sample))
            if fields is not None:
                sample.update(start_ticks=fields[8], monotonic_ns=time.monotonic_ns(),
                              rss_bytes=fields[6], footprint_bytes=fields[7],
                              cpu_mach_ticks=fields[0] + fields[1])
                if self.companion_pid is not None:
                    other = program_read(self.companion_pid, self._usage, sample, "companion_")
                    if other is None:
                        sample["companion_missing"] = True
                    else:
                        sample.update(companion_start_ticks=other[8], companion_rss_bytes=other[6],
                                      companion_footprint_bytes=other[7],
                                      companion_cpu_mach_ticks=other[0] + other[1],
                                      pair_read_span_ns=time.monotonic_ns() - sample["monotonic_ns"])
                self.samples.append(sample)
            self.done.wait(SAMPLE_SECONDS)

    def __enter__(self) -> "Sampler":
        self.thread.start()
        return self

    def __exit__(self, *_args: object) -> None:
        self.done.set()
        self.thread.join()


def write_wrappers(directory: Path, binary_dir: Path, toggles: dict[str, str]) -> dict:
    directory.mkdir(parents=True, exist_ok=True)
    record = {}
    for name in ("haider", "haiderd", "haider-tui"):
        source = binary_dir / name
        if not source.is_file():
            continue
        # Environment assignments are fixed key/value literals parsed from
        # argparse, never a shell expansion of user-provided content.
        env_prefix = " ".join(f"{key}={value}" for key, value in sorted({**toggles, "HAIDER_DISCOVERY_DISABLED": "1"}.items()))
        command = f'exec /usr/bin/sandbox-exec -f "{POLICY}" "{source}" "$@"'
        script = "#!/bin/sh\n" + (f"export {env_prefix}\n" if env_prefix else "") + command + "\n"
        wrapper = directory / name
        wrapper.write_text(script)
        wrapper.chmod(0o700)
        record[name] = {"wrapper": str(wrapper), "source": str(source),
                        "source_sha256": sha256(source), "sandbox_argv":
                        ["/usr/bin/sandbox-exec", "-f", str(POLICY), str(source), "<args>"]}
    return record


def summary(values):
    return median_mad(values) if values and None not in values else None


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
            started = time.monotonic_ns()
            profile.ready()
            pid, _, row["status"] = profile.status()
            row["pid"] = pid

            def capture(seconds):
                start = time.monotonic_ns()
                snap = snapshot(args.helper, pid, binary_dir / "haiderd",
                                output / f"idle-{repeat+1}-{seconds}s.json",
                                args.diagnostics and repeat == 0 and seconds == 2)
                return checkpoint(snap, seconds, started, start, time.monotonic_ns())

            with Sampler(pid) as samples:
                for seconds in (2, 10):
                    time.sleep(max(0, (started - time.monotonic_ns()) / 1e9 + seconds))
                    if seconds == 2:
                        row["snapshots"]["2s"] = capture(2)
            row["snapshots"]["10s"] = capture(10)
            row["samples"] = samples.samples
            if samples.samples:
                row["start_ticks"] = samples.samples[0]["start_ticks"]
            for key in ("rss_bytes", "footprint_bytes"):
                row["sampled_peak_" + key] = max((s[key] for s in samples.samples), default=None)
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

    def settled(key):
        return summary([r["snapshots"]["10s"].get("rusage_v6", {}).get(key) for r in rows])

    report = {"schema": SCHEMA["r1"], "contender": args.contender,
              "binary_dir": str(binary_dir), "binary_hashes_before": hashes_before,
              "binary_hashes_after": hashes_after, "hashes_unchanged": hashes_before == hashes_after,
              "sampler_cadence_ms": SAMPLE_SECONDS * 1000, "repeats": args.repeats,
              "rss_peak": summary([r["sampled_peak_rss_bytes"] for r in rows]),
              "rss_settled_10s": settled("rss_bytes"),
              "footprint_10s": settled("footprint_bytes"),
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
