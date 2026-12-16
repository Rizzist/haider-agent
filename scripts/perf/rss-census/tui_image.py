#!/usr/bin/env python3
"""R11: a real PNG turn through a loopback Anthropic Messages fake and live TUI."""

from __future__ import annotations

import argparse
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import statistics
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[2] / "scripts/qa-gate"))
from turnperf_support import (  # noqa: E402
    PROVIDER_ID, MODEL_ID, ThrowawayProfile, validate_jsonl, wait_session_idle,
)
from tui_live_short import digest, pty_probe, write_png, workload_timing  # noqa: E402
from measure import slot_state  # noqa: E402


def sse_event(name: str, body: dict) -> bytes:
    return f"event: {name}\ndata: {json.dumps(body, separators=(',', ':'))}\n\n".encode()


def response() -> bytes:
    return b"".join((
        sse_event("message_start", {"type": "message_start", "message": {
            "id": "msg_rss_census", "type": "message", "role": "assistant", "content": [],
            "model": MODEL_ID, "usage": {"input_tokens": 15, "output_tokens": 4}}}),
        sse_event("content_block_start", {"type": "content_block_start", "index": 0,
                                          "content_block": {"type": "text", "text": ""}}),
        sse_event("content_block_delta", {"type": "content_block_delta", "index": 0,
                                          "delta": {"type": "text_delta", "text": "turnperf complete"}}),
        sse_event("content_block_stop", {"type": "content_block_stop", "index": 0}),
        sse_event("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                                    "usage": {"output_tokens": 4}}),
        sse_event("message_stop", {"type": "message_stop"}),
    ))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    requests: list[dict]

    def log_message(self, _format: str, *_args: object) -> None:
        pass

    def do_POST(self) -> None:  # noqa: N802
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        body = json.loads(raw)
        image_blocks = []
        for message in body.get("messages", []):
            for block in message.get("content", []):
                if isinstance(block, dict) and block.get("type") == "image":
                    source = block.get("source", {})
                    encoded = source.get("data", "")
                    decoded = base64.b64decode(encoded, validate=True)
                    image_blocks.append({"type": source.get("type"),
                                         "media_type": source.get("media_type"),
                                         "encoded_bytes": len(encoded),
                                         "decoded_bytes": len(decoded),
                                         "decoded_sha256": hashlib.sha256(decoded).hexdigest()})
        self.requests.append({"path": self.path, "model": body.get("model"),
                              "image_blocks": image_blocks,
                              "body_bytes": len(raw), "request_kind": self.headers.get("X-Haider-Request-Kind")})
        payload = response()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
        self.wfile.flush()

    def do_GET(self) -> None:  # noqa: N802
        if self.path.rstrip("/").endswith("/models"):
            payload = json.dumps({"data": [{"id": MODEL_ID, "type": "model",
                                            "display_name": MODEL_ID}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        else:
            self.send_error(404)


class FakeAnthropic:
    def __init__(self) -> None:
        self.requests: list[dict] = []
        handler = type("RssCensusAnthropicHandler", (Handler,), {"requests": self.requests})
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.server.daemon_threads = True
        self.server.block_on_close = False
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        host, port = self.server.server_address[:2]
        return f"http://{host}:{port}"

    def __enter__(self) -> "FakeAnthropic":
        self.thread.start()
        return self

    def __exit__(self, *_args: object) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


def median_mad(values: list[int]) -> dict:
    median = int(statistics.median(values))
    return {"median": median, "mad": int(statistics.median(abs(v - median) for v in values)),
            "min": min(values), "max": max(values)}


def one(args: argparse.Namespace, index: int, row: dict) -> None:
    root = Path(tempfile.mkdtemp(prefix="rc.", dir="/tmp"))
    row.update(root=str(root), load_1m_start=os.getloadavg()[0], slot_state_start=slot_state())
    profile = None
    try:
        with FakeAnthropic() as provider:
            profile = ThrowawayProfile(args.bin_dir, provider.base_url, root=root / "profile")
            config = json.loads((profile.profile / "providers.json").read_text())
            config["providers"][0]["api_family"] = "anthropic_messages"
            (profile.profile / "providers.json").write_text(json.dumps(config) + "\n")
            png = write_png(root / "rss-census.png")
            row["png"] = png
            profile.ready()
            daemon_pid, _, _ = profile.status()
            row["daemon_pid"] = daemon_pid
            argv = ["run", "-p", "describe this local image", "--provider", PROVIDER_ID,
                    "--model", MODEL_ID, "--output", "jsonl", "--timeout", "20s",
                    "--attach", png["path"]]
            workload_started_ns = time.monotonic_ns()
            result = profile.command(argv, timeout=45, observe_pid=daemon_pid)
            (args.output / f"turn-{index}.jsonl").write_text(result.stdout)
            row["turn"] = {"argv": list(result.argv),
                           "launcher_script": profile.haider.read_text(),
                           "exit_code": result.returncode,
                           "client_tree_cpu_ms": result.cpu_ms,
                           "wall_ms": result.wall_ms,
                           "stderr_tail": result.stderr[-500:]}
            if result.returncode or result.timed_out:
                raise RuntimeError(f"image turn failed {result.returncode}: {result.stderr[-500:]}")
            parsed = validate_jsonl(result.stdout, "single")
            row["session_id"] = parsed["session_id"]
            wait_session_idle(profile, parsed["session_id"])
            row["provider_requests"] = provider.requests
            image_blocks = [block for request in provider.requests for block in request["image_blocks"]]
            if len(image_blocks) != 1 or image_blocks[0]["decoded_sha256"] != png["sha256"]:
                raise RuntimeError("fake Anthropic provider did not receive the exact PNG block")
            row["tui"] = pty_probe(profile, parsed["session_id"], args, index)
            row["workload_timing"] = workload_timing([row["turn"]], row["tui"], workload_started_ns)
            painted = (args.output / f"tui-{index}-pty.txt").read_text()
            # Ratatui may place cursor moves inside the word "attachment".
            # The marker and the submitted prompt together identify the
            # rendered transcript row; the provider ledger proves its image.
            row["image_attachment_on_screen"] = "[+1" in painted and "describe this local image" in painted
            if not row["image_attachment_on_screen"]:
                raise RuntimeError("live TUI did not render the submitted image attachment")
            row["load_1m_end"] = os.getloadavg()[0]
            row["slot_state_end"] = slot_state()
            row["outcome"] = "PASS"
    finally:
        if profile is not None:
            profile.dispose(observed_pid=row.get("daemon_pid"))
            row["cleanup"] = "exact_profile_stopped"
        shutil.rmtree(root)
        row["scratch_removed"] = True


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--tui-binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    before = digest(args.tui_binary)
    daemon_before = digest(args.tui_binary.parent / "haiderd")
    rows = []
    for index in range(1, args.repeats + 1):
        row = {"repeat": index, "outcome": "FAIL"}
        rows.append(row)
        try:
            one(args, index, row)
        finally:
            checkpoint = args.output / "runs.json.tmp"
            checkpoint.write_text(json.dumps(rows, indent=2) + "\n")
            checkpoint.replace(args.output / "runs.json")
        print(f"R11 repeat={index} TUI peak={row['tui']['sampled_peak_rss_bytes']}", flush=True)
    after = digest(args.tui_binary)
    daemon_after = digest(args.tui_binary.parent / "haiderd")
    report = {"schema": "rss-census-tui-image-v1", "binary": str(args.tui_binary),
              "sha256_before": before, "sha256_after": after,
              "daemon_sha256_before": daemon_before, "daemon_sha256_after": daemon_after,
              "hashes_unchanged": before == after and daemon_before == daemon_after,
              "repeats": args.repeats, "rows": rows,
              "rss_peak_bytes": median_mad([row["tui"]["sampled_peak_rss_bytes"] for row in rows]),
              "rss_settled_bytes": median_mad([row["tui"]["settled"]["rusage_v6"]["rss_bytes"] for row in rows]),
              "footprint_bytes": median_mad([row["tui"]["settled"]["rusage_v6"]["footprint_bytes"] for row in rows])}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if not report["hashes_unchanged"]:
        raise RuntimeError("binary hash changed")


if __name__ == "__main__":
    main()
