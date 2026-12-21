#!/usr/bin/env python3
"""R9 live three-turn session through a fixed PTY, with owned daemon cleanup."""

from __future__ import annotations

from run_seal import SCHEMA, completed_turn

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
from time_units import CPU_KEYS, exact, reading, time_ms
import struct
import sys
import tempfile
import termios
import time
import zlib

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(REPO / "scripts/qa-gate"))
from turnperf_support import (  # noqa: E402
    FakeProvider, ThrowawayProfile, assert_provider_ledger,
    wait_session_idle, run_arguments,
)
sys.path.insert(0, str(HERE))
from measurements import Unavailable, checkpoint, tui_samples
from measure import sha256 as digest, Sampler, snapshot, slot_state, summary  # noqa: E402

SIZE = (36, 118)


def write_png(path: Path) -> dict:
    """Make a deterministic 128×128 RGB fixture without third-party packages."""
    width = height = 128
    pixels = bytearray()
    for y in range(height):
        pixels.append(0)  # PNG filter: none
        for x in range(width):
            pixels.extend(((x * 3 + y) & 255, (x + y * 5) & 255, (x ^ y) & 255))

    def chunk(tag: bytes, payload: bytes) -> bytes:
        body = tag + payload
        return len(payload).to_bytes(4, "big") + body + (zlib.crc32(body) & 0xffffffff).to_bytes(4, "big")

    contents = (b"\x89PNG\r\n\x1a\n"
                + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
                + chunk(b"IDAT", zlib.compress(bytes(pixels), 9))
                + chunk(b"IEND", b""))
    path.write_bytes(contents)
    return {"path": str(path), "width": width, "height": height,
            "bytes": len(contents), "sha256": hashlib.sha256(contents).hexdigest()}


def workload_timing(turns: list[dict], tui: dict, started_ns: int) -> dict:
    """B-style product CPU through settle; helper/provider CPU is excluded."""
    if "unavailable" in tui:
        return {"unavailable": tui["unavailable"]}
    parts = {k: exact(tui["checkpoint_cpu"][k]) for k in ("tui_tree_cpu_ns", "daemon_lifetime_tree_cpu_ns")}
    cli = sum(round(exact(turn["client_tree_cpu_ms"]) * 10**6) for turn in turns)
    return {"cli_turn_tree_cpu_ns": cli, "tui_tree_cpu_ns": parts["tui_tree_cpu_ns"],
            "daemon_lifetime_tree_cpu_ns": parts["daemon_lifetime_tree_cpu_ns"],
            "product_cpu_ns": cli + sum(parts.values()),
            "wall_ns": tui["checkpoint_monotonic_ns"] - started_ns,
            "scope": "turn CLIs including reaped children + TUI and daemon lifetime CPU through paint/settle; wall starts before the first turn; profile-bootstrap/status CLIs and helper/provider CPU excluded"}


def pty_probe(profile: ThrowawayProfile, session_id: str, args: argparse.Namespace,
              index: int, image: dict | None = None) -> dict:
    child, fd = pty.fork()
    if child == 0:
        os.environ.clear()
        os.environ.update(profile.env)
        os.execve(str(profile.haider), [str(profile.haider), "tui", "--session", session_id],
                  profile.env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", *SIZE, 0, 0))
    os.kill(child, signal.SIGWINCH)
    output = bytearray()
    status = None
    try:
        companion_pid, _, _ = profile.status()
        with Sampler(child, companion_pid) as sampler:
            deadline = time.monotonic() + 35
            while time.monotonic() < deadline:
                readable, _, _ = select.select([fd], [], [], .05)
                if readable:
                    try:
                        chunk = os.read(fd, 65536)
                    except OSError:
                        chunk = b""
                    if not chunk:
                        raise RuntimeError("TUI exited before live frame")
                    output.extend(chunk)
                if b"\x1b[?1049h" in output and b"turnperf" in output and b"complete" in output:
                    break
            else:
                raise TimeoutError("live session and alt-screen did not paint")
            image_on_screen = False
            if image is not None:
                os.write(fd, f"/attach {image['path']}\r".encode())
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    readable, _, _ = select.select([fd], [], [], .05)
                    if readable:
                        try:
                            chunk = os.read(fd, 65536)
                        except OSError:
                            chunk = b""
                        if not chunk:
                            raise RuntimeError("TUI exited during image upload")
                        output.extend(chunk)
                    if b"rss-census.png" in output and (b"[image" in output or b"image" in output):
                        image_on_screen = True
                        break
                if not image_on_screen:
                    raise TimeoutError("image attachment chip did not paint")
            painted = time.monotonic_ns()
            while time.monotonic_ns() < painted + 2_000_000_000:
                readable, _, _ = select.select([fd], [], [], .05)
                if readable:
                    try:
                        chunk = os.read(fd, 65536)
                    except OSError:
                        chunk = b""
                    if not chunk:
                        raise RuntimeError("TUI exited during settle")
                    output.extend(chunk)
        checkpoint_ns = time.monotonic_ns()

        def lifetime_ns(sample):
            return round(sum(time_ms(sample, k) for k in CPU_KEYS) * 10**6)

        def settled(pid, binary, name):
            start = time.monotonic_ns()
            snap = snapshot(args.helper, pid, binary, args.output / f"{name}-{index}-settled.json", False)
            return checkpoint(snap, 2, painted, start, time.monotonic_ns())

        client, daemon = reading(child), reading(companion_pid)
        checkpoint_cpu = {"tui_tree_cpu_ns": lifetime_ns(client),
                          "daemon_lifetime_tree_cpu_ns": lifetime_ns(daemon)}
        point = checkpoint({}, 2, painted, checkpoint_ns, time.monotonic_ns())
        tui_snapshot = settled(child, args.tui_binary, "tui")
        daemon_snapshot = settled(companion_pid, args.tui_binary.parent / "haiderd", "daemon")
        stream = dict(samples=sampler.samples, painted_monotonic_ns=painted,
                      program=str(args.tui_binary.resolve()),
                      companion_program=str((args.tui_binary.parent / "haiderd").resolve()))
        stream["sampled_peak_rss_bytes"] = None
        if "unavailable" not in point:
            try:
                stream["sampled_peak_rss_bytes"] = max(s["rss_bytes"] for s in tui_samples(stream))
                for sample in tui_samples(stream, paired=True):
                    for key in ("rss_bytes", "footprint_bytes"):
                        sample["combined_" + key] = sample[key] + sample["companion_" + key]
            except Unavailable as error:
                stream["pair_unavailable"] = str(error)
                if stream["sampled_peak_rss_bytes"] is None:
                    stream["peak_unavailable"] = str(error)
        return {"pid": child, "argv": [str(profile.haider), "tui", "--session", session_id],
                "pty_size": {"rows": SIZE[0], "columns": SIZE[1]},
                "alt_screen_seen": b"\x1b[?1049h" in output,
                "reply_on_screen": b"turnperf" in output and b"complete" in output,
                "image_draft_on_screen": image_on_screen,
                "image_fixture": image,
                "pty_output_bytes": len(output), "pty_output_sha256": hashlib.sha256(output).hexdigest(),
                **point, **stream,
                "settled": tui_snapshot, "daemon_settled": daemon_snapshot,
                "start_ticks": client["start_ticks"], "companion_start_ticks": daemon["start_ticks"],
                "checkpoint_monotonic_ns": checkpoint_ns,
                "checkpoint_cpu": checkpoint_cpu,
                "companion_pid": companion_pid,
                "combined_method": "simultaneous_sample",
                "combined_sample_note": "two sequential libproc reads in one 2 ms sampler iteration; pair_read_span_ns is recorded"}
    finally:
        (args.output / f"tui-{index}-pty.txt").write_text(output.decode("utf-8", "replace"))
        (args.output / f"tui-{index}-pty-meta.json").write_text(json.dumps({
            "pid": child, "output_bytes": len(output), "alt_screen_seen": b"\x1b[?1049h" in output,
            "reply_on_screen": b"turnperf" in output and b"complete" in output}) + "\n")
        for _ in range(3):
            try:
                os.write(fd, b"\x03")
            except OSError:
                break
            time.sleep(.2)
        # The PTY master is the terminal lifetime. Closing it sends HUP to
        # the sandboxed TUI descendant before we wait on the wrapper parent.
        os.close(fd)
        for sig in (None, signal.SIGTERM, signal.SIGKILL):
            if sig is not None:
                try:
                    os.kill(child, sig)
                except ProcessLookupError:
                    pass
            deadline = time.monotonic() + 2
            while time.monotonic() < deadline:
                done, candidate_status = os.waitpid(child, os.WNOHANG)
                if done:
                    status = candidate_status
                    break
                time.sleep(.05)
            if status is not None:
                break
        (args.output / f"tui-{index}-exit.json").write_text(
            json.dumps({"pid": child, "wait_status": status,
                        "exit_code": os.waitstatus_to_exitcode(status) if status is not None else None,
                        "cleanup_note": "SIGKILL sent to exact PTY child; wait timed out" if status is None else "reaped"}) + "\n")


def one(args: argparse.Namespace, index: int, row=None) -> dict:
    root = Path(tempfile.mkdtemp(prefix="rc.", dir="/tmp"))
    if row is None:
        row = {}
    row.update(repeat=index, root=str(root), load_1m_start=os.getloadavg()[0],
               slot_state_start=slot_state(), turns=[])
    profile = None
    with FakeProvider(root / "provider-ledger.jsonl") as provider:
        try:
            profile = ThrowawayProfile(args.bin_dir, provider.base_url, root=root / "profile")
            profile.ready()
            daemon_pid, _, _ = profile.status()
            row["daemon_pid"] = daemon_pid
            session_id = None
            workload_started_ns = time.monotonic_ns()
            for turn_index in range(3):
                provider.state.begin_case("single")
                argv = (run_arguments("single")
                        if session_id is None else
                        ["run", "-p", f"tui short {turn_index}", "--session", session_id,
                         "--output", "jsonl", "--timeout", "20s"])
                result = profile.command(argv, timeout=45, observe_pid=daemon_pid)
                (args.output / f"turn-{index}-{turn_index}.jsonl").write_text(result.stdout)
                if result.returncode or result.timed_out:
                    raise RuntimeError(f"turn {turn_index} exit={result.returncode}: {result.stderr[-250:]}")
                parsed = completed_turn(result.stdout, "single", session_id is not None)
                if any(t["run_id"] == parsed["run_id"] for t in row["turns"]):
                    raise RuntimeError("repeated run")
                if session_id is not None and parsed["session_id"] != session_id:
                    raise RuntimeError("follow-up turn created another session")
                session_id = parsed["session_id"]
                wait_session_idle(profile, session_id)
                if not provider.state.wait_idle(2):
                    raise RuntimeError("fake provider did not settle")
                ledger = provider.state.snapshot_case()
                assert_provider_ledger(ledger, "single")
                row["turns"].append({"index": turn_index, "argv": argv,
                                     "session_id": session_id, "run_id": parsed["run_id"],
                                     "exit_code": result.returncode,
                                     "client_tree_cpu_ms": result.cpu_ms,
                                     "wall_ms": result.wall_ms,
                                     "provider_requests": len(ledger)})
            row["session_id"] = session_id
            image = write_png(root / "rss-census.png") if args.image else None
            row["tui"] = pty_probe(profile, session_id, args, index, image)
            row["workload_timing"] = workload_timing(row["turns"], row["tui"], workload_started_ns)
            row["load_1m_end"] = os.getloadavg()[0]
            row["slot_state_end"] = slot_state()
            row["outcome"] = "PASS"
            (args.output / f"provider-ledger-{index}.json").write_text(
                json.dumps(provider.state.read_disk_ledger(), indent=2) + "\n")
            return row
        finally:
            if profile is not None:
                profile.dispose(observed_pid=row.get("daemon_pid"))
                row["cleanup"] = "exact_profile_stopped"
            shutil.rmtree(root)
            row["scratch_removed"] = True


def collect_live(scenario, description, run):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--tui-binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    if scenario == "r9":
        parser.add_argument("--image", action="store_true", help="upload a local PNG as a draft")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    os.environ["HAIDER_RSS_CENSUS_NATIVE_ONLY"] = "1"
    before = digest(args.tui_binary)
    daemon = args.tui_binary.parent / "haiderd"
    daemon_before = digest(daemon)
    rows = []
    for index in range(1, args.repeats + 1):
        row = {"repeat": index, "outcome": "FAIL"}
        rows.append(row)
        try:
            run(args, index, row)
        finally:
            path = args.output / "runs.json.tmp"
            path.write_text(json.dumps(rows, indent=2) + "\n")
            path.replace(args.output / "runs.json")
        print(f"{scenario} repeat={index} TUI peak={row['tui']['sampled_peak_rss_bytes']}", flush=True)

    def settled(key):
        return summary([r["tui"]["settled"].get("rusage_v6", {}).get(key) for r in rows])

    after, daemon_after = digest(args.tui_binary), digest(daemon)
    report = {"schema": SCHEMA[scenario], "binary": str(args.tui_binary),
              "sha256_before": before, "sha256_after": after,
              "daemon_sha256_before": daemon_before, "daemon_sha256_after": daemon_after,
              "hashes_unchanged": before == after and daemon_before == daemon_after,
              "repeats": args.repeats, "rows": rows,
              "rss_peak_bytes": summary([r["tui"]["sampled_peak_rss_bytes"] for r in rows]),
              "rss_settled_bytes": settled("rss_bytes"), "footprint_bytes": settled("footprint_bytes")}
    if scenario == "r9":
        report.update(image_draft_mode=args.image, turns_per_session=3)
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if not report["hashes_unchanged"]:
        raise RuntimeError("TUI or daemon binary changed")


if __name__ == "__main__":
    collect_live("r9", __doc__, one)
