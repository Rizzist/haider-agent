#!/usr/bin/env python3
"""R8: fake-provider concurrent turns followed by native session close.

Each width uses a fresh sandboxed daemon and N independent UDS clients. One
short user message is submitted per distinct session. A real turn terminal and
idle event are required before session.detach(close_session=true) is sent.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(HERE))
from measure import Sampler, snapshot, slot_state  # noqa: E402
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
from turnperf_support import cpu_accounting_self_check, process_cpu_times  # noqa: E402

AUDIT = REPO / "scripts/qa-gate/session-close-audit.py"
SPEC = importlib.util.spec_from_file_location("session_close_audit", AUDIT)
assert SPEC and SPEC.loader
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)
Client = MODULE.Client
POLICY = Path("/Users/rizzist/Developer/haiderharness/state/evidence/973-accounts-ux/10-verify3-opus/loopback-only.sb")


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


def wait_endpoint(root: Path, process: subprocess.Popen) -> Path:
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        sockets = list((root / "runtime").rglob("*.sock"))
        if sockets:
            return sockets[0]
        if process.poll() is not None:
            raise RuntimeError(f"daemon exited during launch: {process.returncode}")
        time.sleep(.02)
    raise TimeoutError("daemon endpoint did not appear")


def turn(client: Client, session_id: str, generation: int, index: int) -> dict:
    command_id = f"r8-turn-{index}"
    submitted = client.call("turn.submit", session_id=session_id,
                            worker_generation=generation, command_id=command_id,
                            text=f"r8 short fixture {index}", attachments=[], mode="queue")
    done = False
    idle = False
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        frame = client.event()
        payload = frame["envelope"]["payload"]
        if payload.get("type") == "run_state" and frame["envelope"].get("run_id") == submitted["run_id"]:
            if payload.get("state") in {"errored", "cancelled"}:
                raise RuntimeError(f"turn {index} ended {payload['state']}")
            done |= payload.get("state") == "done"
        if done and payload.get("type") == "session_state" and payload.get("state") == "idle":
            idle = True
            break
    if not (done and idle):
        raise TimeoutError(f"turn {index} did not finish and idle")
    return {"command_id": command_id, "session_id": session_id, "submitted": submitted,
            "done": done, "idle": idle}


def one(args: argparse.Namespace, width: int, repeat: int, binary: Path) -> dict:
    root = Path(tempfile.mkdtemp(prefix="rc.", dir="/tmp"))
    (root / "home").mkdir()
    (root / "runtime").mkdir()
    script = [step for _ in range(width + 4)
              for step in ({"step": "emit_text", "text": "retention-needle"},
                           {"step": "finish", "reason": "end_turn"})]
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("HAIDER_") and not key.endswith(("_API_KEY", "_TOKEN", "_SECRET"))}
    env.update(HOME=str(root / "home"), USERPROFILE=str(root / "home"), TMPDIR=str(root),
               HAIDER_DISCOVERY_DISABLED="1", HAIDER_TEST_DEVICE_NAME="test-mac",
               HAIDER_TEST_FAKE_PROVIDER=json.dumps(script, separators=(",", ":")))
    for key, value in args.toggle:
        env[key] = value
    argv = ["/usr/bin/sandbox-exec", "-f", str(POLICY), str(binary),
            "--profile", "rss-census", "--store-dir", str(root / "store"),
            "--runtime-dir", str(root / "runtime")]
    label = f"r8-w{width}-n{repeat}"
    log_path = args.output / f"{label}.daemon.log"
    result = {"width": width, "repeat": repeat, "root": str(root), "argv": argv,
              "load_1m_start": os.getloadavg()[0], "fake_provider_steps": script,
              "slot_state_start": slot_state(),
              "toggle": dict(args.toggle)}
    clients = []
    with log_path.open("w") as log:
        process = subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL,
                                   stdout=log, stderr=subprocess.STDOUT)
        result["pid"] = process.pid
        try:
            endpoint = wait_endpoint(root, process)
            result["endpoint"] = str(endpoint)
            for index in range(width):
                client = Client(endpoint, args.output / f"{label}-wire-{index}.jsonl")
                if "session_close_v1" not in client.welcome.get("features", []):
                    raise RuntimeError("native session close is unavailable")
                created = client.call("session.create", command_id=f"r8-create-{index}",
                                      cwd=str(root), provider="fake", model="fake-model",
                                      max_tokens=4096)
                session_id = created["session_id"]
                attached = client.call("session.attach", session_id=session_id,
                                       after_seq=0, mode="control")
                clients.append((client, session_id, created["worker_generation"],
                                attached["attachment_id"]))
            cpu_before = process_cpu_times(process.pid)
            started = time.monotonic_ns()
            with Sampler(process.pid) as sampler:
                with ThreadPoolExecutor(max_workers=width) as pool:
                    futures = [pool.submit(turn, client, session_id, generation, index)
                               for index, (client, session_id, generation, _) in enumerate(clients)]
                    result["turns"] = [future.result(timeout=60) for future in futures]
            result["turn_wall_ns"] = time.monotonic_ns() - started
            cpu_after = process_cpu_times(process.pid)
            cpu_delta = cpu_after.delta(cpu_before)
            result["turn_cpu_ms"] = cpu_delta.self_ms + cpu_delta.reaped_children_ms
            result["turn_reaped_children_cpu_ms"] = cpu_delta.reaped_children_ms
            result["cpu_accounting"] = "proc_pid_rusage user+sys plus reaped children; Mach timebase converted"
            result["samples"] = sampler.samples
            if not sampler.samples:
                raise RuntimeError("2 ms sampler got no concurrent-turn samples")
            result["peak_rss_bytes"] = max(s["rss_bytes"] for s in sampler.samples)
            result["peak_footprint_bytes"] = max(s["footprint_bytes"] for s in sampler.samples)
            result["post_turn"] = snapshot(args.helper, process.pid, binary,
                                           args.output / f"{label}-post-turn.json", args.diagnostics)
            result["native_closes"] = []
            for client, session_id, _, attachment in clients:
                closed = client.call("session.detach", attachment_id=attachment,
                                     close_session=True)
                if closed.get("closed_session_id") != session_id:
                    raise RuntimeError(f"native close not acknowledged: {closed}")
                result["native_closes"].append(closed)
            result["post_close"] = snapshot(args.helper, process.pid, binary,
                                            args.output / f"{label}-post-close.json", args.diagnostics)
            if args.close_settle_seconds > 0:
                time.sleep(args.close_settle_seconds)
                result["post_close_settled"] = snapshot(
                    args.helper, process.pid, binary,
                    args.output / f"{label}-post-close-settled.json", args.diagnostics)
            result["load_1m_end"] = os.getloadavg()[0]
            result["slot_state_end"] = slot_state()
            result["outcome"] = "PASS"
            return result
        finally:
            for client, _, _, _ in clients:
                client.socket.close()
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()  # exact PID created above, never a peer daemon
                process.wait(timeout=5)
            result["daemon_exit_code"] = process.returncode
            shutil.rmtree(root)
            result["scratch_removed"] = True


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--close-settle-seconds", type=float, default=0,
                        help="optional idle interval after acknowledged native close")
    parser.add_argument("--diagnostics", action="store_true",
                        help="separate slow footprint/vmmap snapshots at post-turn and post-close")
    parser.add_argument("--width", type=int, action="append", choices=[1, 2, 4, 8])
    parser.add_argument("--toggle", action="append", nargs=2, default=[], metavar=("KEY", "VALUE"))
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    cpu_check = cpu_accounting_self_check()
    before = digest(args.binary)
    rows = []
    for width in args.width or [1, 2, 4, 8]:
        for repeat in range(1, args.repeats + 1):
            row = one(args, width, repeat, args.binary)
            rows.append(row)
            (args.output / "runs.json").write_text(json.dumps(rows, indent=2) + "\n")
            print(f"R8 width={width} repeat={repeat} peak={row['peak_rss_bytes']} close={row['post_close']['rusage_v6']['rss_bytes']}", flush=True)
    summary = {str(width): {field: median_mad([r[field] for r in rows if r["width"] == width])
                            for field in ("peak_rss_bytes", "peak_footprint_bytes", "turn_wall_ns")}
               for width in args.width or [1, 2, 4, 8]}
    after = digest(args.binary)
    report = {"schema": "rss-census-r8-v1", "binary": str(args.binary), "sha256_before": before,
              "sha256_after": after, "hashes_unchanged": before == after,
              "cpu_accounting_self_check": cpu_check,
              "sampler_cadence_ms": 2, "repeats": args.repeats, "widths": summary, "runs": rows}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if before != after:
        raise RuntimeError("binary changed during R8 measurement")


if __name__ == "__main__":
    main()
