#!/usr/bin/env python3
"""Capture the real eight-request headless workflow and its discovery cost.

Run this program under the lane's loopback-only sandbox. Both cases use the
same binaries and fake provider; the only lever is the explicit coding profile
versus the new headless default. Discovery shares an ordinary tool batch, so
the extra tool call needs no extra provider round trip. Counts include every
complete captured input and output with the pinned AHRB reference tokenizer.
"""

from __future__ import annotations

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import signal
import threading

from economydiet_measure import ReferenceTokenizer, canonical
from turnperf_support import (
    MODEL_ID, PROVIDER_ID, ProofError, ThrowawayProfile, chat_chunk, sha256_file,
)


TRACKING = {"todo_write", "task_outcome"}
FINAL_TEXT = "discovery fixture complete"


class Provider:
    def __init__(self):
        self.requests: list[dict] = []
        self.replies: list[dict] = []
        self.failure_probe = False
        self.errors: list[str] = []
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):  # noqa: N802
                payload = canonical({"object": "list", "data": [{"id": MODEL_ID, "object": "model", "created": 1}]})
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self):  # noqa: N802
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                owner.requests.append(body)
                try:
                    calls, text = owner.response(body)
                    reply = {"role": "assistant"}
                    if calls:
                        reply["tool_calls"] = [dict(call, index=index) for index, call in enumerate(calls)]
                    else:
                        reply["content"] = text
                    owner.replies.append(reply)
                    payload = chat_chunk(MODEL_ID, reply) + chat_chunk(MODEL_ID, {}, "tool_calls" if calls else "stop") + b"data: [DONE]\n\n"
                except Exception as error:
                    owner.errors.append(str(error))
                    payload = chat_chunk(MODEL_ID, {"content": "fixture error"}) + chat_chunk(MODEL_ID, {}, "stop") + b"data: [DONE]\n\n"
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server.server_port}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_args):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def response(self, body):
        number = len(self.requests)
        names = {tool["function"]["name"] for tool in body["tools"]}

        def call(name, args):
            if name not in names:
                raise ProofError(f"request {number} cannot call unadvertised {name}")
            return {"id": f"fixture-{number}-{name}", "type": "function", "function": {"name": name, "arguments": json.dumps(args, separators=(",", ":"))}}

        if self.failure_probe:
            # Restart recovery must restore both discoveries without calling
            # list_tools again; exercise the real actor-owned outcome route.
            if not TRACKING <= names:
                raise ProofError("restart did not restore both tracking tools")
            return [call("task_outcome", {"status": "failure", "reason": "Deliberate discovery fixture failure"})], None
        actions = {
            1: ("fs_write", {"path": "task.txt", "content": "before\n"}),
            2: ("fs_read", {"path": "task.txt"}),
            3: ("fs_edit", {"path": "task.txt", "edits": [{"old": "before", "new": "after"}]}),
            4: ("fs_read", {"path": "task.txt"}),
            5: ("fs_search", {"path": ".", "pattern": "after"}),
            6: ("fs_glob", {"path": ".", "pattern": "*.txt"}),
            7: ("todo_write", {"items": [{"id": 1, "text": "Verify fixture edit", "state": "completed"}]}),
        }
        if number == 8:
            if not TRACKING <= names:
                raise ProofError("both discoveries must be callable after one list_tools")
            return [], FINAL_TEXT
        if number not in actions:
            raise ProofError(f"unexpected repair request {number}")
        calls = [call(*actions[number])]
        if number == 6 and not TRACKING <= names:
            calls.append(call("list_tools", {"filter": "todo_write,task_outcome"}))
        return calls, None


def refresh_catalog(profile: ThrowawayProfile, output: Path):
    # Custom providers become selectable only after a real catalog fetch.
    # Keep setup outside the eight measured chat requests in both cases.
    result = profile.command(["models", "--refresh", PROVIDER_ID, "--json"], timeout=60)
    (output / "models.stdout").write_text(result.stdout)
    (output / "models.stderr").write_text(result.stderr)
    if result.returncode:
        raise ProofError(f"fixture model refresh failed: exit={result.returncode}")
    try:
        catalog = json.loads(result.stdout)
        provider = next(row for row in catalog["providers"] if row["provider"] == PROVIDER_ID)
        ready = provider["inventory"]["state"] == "fetched" and provider["availability"] == "available"
    except (json.JSONDecodeError, KeyError, TypeError, StopIteration) as error:
        raise ProofError("fixture model refresh returned no valid target catalog") from error
    if not ready:
        raise ProofError(f"fixture provider {PROVIDER_ID} is not fetched and available")


def case(bin_dir: Path, output: Path, profile_name: str | None, tokenizer: ReferenceTokenizer):
    with Provider() as provider:
        profile = ThrowawayProfile(bin_dir, provider.url)
        if profile_name:
            profile.env["HAIDER_TOOL_PROFILE"] = profile_name
        try:
            output.mkdir(parents=True, exist_ok=True)
            (output / "profile-root.txt").write_text(str(profile.root) + "\n")
            refresh_catalog(profile, output)
            argv = ["run", "-p", "Edit task.txt from before to after, verify it, complete the todo and finish.", "--provider", PROVIDER_ID, "--model", MODEL_ID, "--json", "--auto-allow", "--allow-writes", "--timeout", "120s"]
            run = profile.command(argv, timeout=150)
            (output / "run.stdout").write_text(run.stdout)
            (output / "run.stderr").write_text(run.stderr)
            # Preserve fake-provider bytes even when an outcome check fails.
            (output / "requests.json").write_text(json.dumps(provider.requests, indent=2) + "\n")
            (output / "replies.json").write_text(json.dumps(provider.replies, indent=2) + "\n")
            result = json.loads(run.stdout)
            if run.returncode != 0 or result.get("response") != FINAL_TEXT or provider.errors:
                raise ProofError(f"scripted workflow failed: exit={run.returncode}, result={result}, errors={provider.errors}")
            if len(provider.requests) != 8:
                raise ProofError(f"expected eight requests, got {len(provider.requests)}")
            if (profile.workspace / "task.txt").read_text() != "after\n":
                raise ProofError("external filesystem outcome differs")
            requests = list(provider.requests)
            replies = list(provider.replies)
            discovery_calls = [call for reply in replies for call in reply.get("tool_calls", []) if call["function"]["name"] == "list_tools"]
            if len(discovery_calls) != (0 if profile_name else 1):
                raise ProofError("wrong discovery call count")
            expected_ids = {call["id"] for reply in replies for call in reply.get("tool_calls", [])}
            tool_results = {event["payload"]["call_id"]: event["payload"]["result"] for event in result["events"] if event["payload"].get("type") == "tool_result"}
            # The wire omits the default Completed status; an absent field
            # still denotes a successful receipt, per BoundedResult's codec.
            if set(tool_results) != expected_ids or any(receipt.get("status", "completed") != "completed" for receipt in tool_results.values()):
                raise ProofError("every scripted tool must have a successful durable receipt")
            run_id, session_id = result["run_id"], result["session_id"]
            stopped = profile.stop()
            if stopped.returncode:
                raise ProofError("owned daemon did not stop")
            # Cold recorded replay must not call a provider or rediscover.
            replay = profile.command(["run", "--replay", run_id, "--json", "--timeout", "120s"], timeout=150)
            (output / "replay.stdout").write_text(replay.stdout)
            (output / "replay.stderr").write_text(replay.stderr)
            replay_result = json.loads(replay.stdout)
            if replay.returncode or replay_result.get("response") != FINAL_TEXT or replay_result.get("events") != result["events"] or len(provider.requests) != 8:
                raise ProofError("cold recorded replay diverged or called provider")
            provider.failure_probe = True
            failure = profile.command(["run", "--session", session_id, "-p", "Exercise the discovered failure tool.", "--json", "--timeout", "120s"], timeout=150)
            (output / "failure.stdout").write_text(failure.stdout)
            (output / "failure.stderr").write_text(failure.stderr)
            failure_result = json.loads(failure.stdout)
            if failure.returncode != 1 or failure_result.get("error", {}).get("code") != "task_failed" or provider.errors:
                raise ProofError(f"explicit failure tool did not execute: {failure_result}, errors={provider.errors}")
            inputs = [tokenizer.count(canonical(body)) for body in requests]
            outputs = [tokenizer.count(canonical(reply)) for reply in replies]
            first = requests[0]
            fixed = {"messages": [m for m in first["messages"] if m["role"] in ("system", "developer")], "tools": first["tools"]}
            return {"exit_code": run.returncode, "outcome": FINAL_TEXT, "file_sha256": hashlib.sha256(b"after\n").hexdigest(), "requests": 8, "tool_calls": sum(len(reply.get("tool_calls", [])) for reply in replies), "discovery_calls": len(discovery_calls), "fixed_reference_tokens": tokenizer.count(canonical(fixed)), "tool_array_bytes": len(canonical(first["tools"])), "input_reference_tokens": inputs, "output_reference_tokens": outputs, "total_reference_tokens": sum(inputs) + sum(outputs), "replay_exit_code": replay.returncode, "failure_exit_code": failure.returncode}
        finally:
            profile.dispose()


def main():
    # A disk-floor stop must unwind the owned profile's finally block, too.
    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupted)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--vocabulary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    tokenizer = ReferenceTokenizer(args.vocabulary)
    args.out.mkdir(parents=True, exist_ok=True)
    baseline = case(args.bin_dir, args.out / "coding", "coding", tokenizer)
    headless = case(args.bin_dir, args.out / "headless", None, tokenizer)
    report = {"method": "single-lever same-binary paired capture; explicit coding emulates previous headless pack", "binaries": {name: {"path": str((args.bin_dir / name).resolve()), "sha256": sha256_file(args.bin_dir / name)} for name in ("haider", "haiderd")}, "tokenizer_sha256": tokenizer.sha256, "coding": baseline, "headless": headless, "net_reference_tokens_saved": baseline["total_reference_tokens"] - headless["total_reference_tokens"]}
    (args.out / "comparison.json").write_text(json.dumps(report, indent=2) + "\n")
    if report["net_reference_tokens_saved"] <= 0:
        raise ProofError("the full scripted task, including discovery, must save tokens")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
