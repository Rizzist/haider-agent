#!/usr/bin/env python3
"""Summarize opt-in retention traces without summing overlapping estimates."""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def snapshot(record: dict) -> dict:
    census = record.get("rss_census")
    if not isinstance(census, dict):
        raise ValueError("trace line has no feature-only rss_census fields")
    prompt = census["prompt_detail"]
    turn = census["turn_setup_detail"]
    warm = census["warm_projection_detail"]
    packs = census["tool_pack_detail"]
    zone = census["allocator_default_zone"]
    if zone.get("zone") != "default":
        raise ValueError("default malloc zone counter is unavailable")
    per_session = prompt["per_session"]
    if len(per_session) != prompt["sessions"]:
        raise ValueError("prompt per-session count disagrees with total")
    for key in ("compiled_projection_message_bytes_estimate", "decoded_body_bytes_estimate",
                "node_spine_bytes_estimate", "index_slots_bytes_lower_bound",
                "reply_text_live_bytes_non_additive"):
        if sum(item[key] for item in per_session) != prompt[key]:
            raise ValueError(f"prompt per-session {key} does not sum to total")
    for name, cache in (("turn setup", turn), ("warm projection", warm)):
        for key in ("entries", "entry_struct_bytes_lower_bound"):
            if sum(item[key] for item in cache["per_session"]) != cache[key]:
                raise ValueError(f"{name} per-session {key} does not sum to total")
    return {
        "phase": record["phase"], "session_id": record["session_id"],
        "head_seq": record["head_seq"],
        "prompt_history": prompt,
        "turn_setup_reductions": turn,
        "warm_projection_cache": warm,
        "observe_digest_bytes_estimate": record["observe_bytes"],
        "observe_session_digest_bytes_estimate": record["observe_session_bytes"],
        "tool_pack_cache": packs,
        "attachments_count": record["attachments"],
        "attachments_owner_struct_bytes_estimate":
            census["attachments_owner_struct_bytes_estimate"],
        "attachments_total_count": census["attachments_total_count"],
        "attachments_total_owner_struct_bytes_estimate":
            census["attachments_total_owner_struct_bytes_estimate"],
        # Older traces also leave these allocations unmeasured.
        "quota_wait_and_partial_reply_bytes": census.get("quota_wait_and_partial_reply_bytes"),
        "run_provider_selection_fold_bytes": census.get("run_provider_selection_fold_bytes"),
        "usage_meter_cache_and_flight_bytes": census.get("usage_meter_cache_and_flight_bytes"),
        "account_lifecycle_and_catalog_cache_bytes":
            census.get("account_lifecycle_and_catalog_cache_bytes"),
        "delivery_queue_and_deferred_reply_bytes": census.get("delivery_queue_and_deferred_reply_bytes"),
        "tool_registry_discovery_definition_bytes":
            census.get("tool_registry_discovery_definition_bytes"),
        "reply_arenas_live_bytes_non_additive": prompt["reply_text_live_bytes_non_additive"],
        "sqlite_memory_used_bytes": census["sqlite_memory_used_bytes"],
        "tokio_worker_threads_configured": census["tokio_worker_threads_configured"],
        "tokio_blocking_threads_observed": census["tokio_blocking_threads_observed"],
        "stack_committed_bytes_from_regions": census["stack_committed_bytes_from_regions"],
        "allocator_default_zone_in_use_bytes": zone["size_in_use_bytes"],
        "allocator_default_zone_allocated_bytes": zone["size_allocated_bytes"],
        "allocator_default_zone_free_but_allocated_bytes":
            zone["size_allocated_bytes"] - zone["size_in_use_bytes"],
        "non_additive_notice": (
            "Cache fields are allocation estimates/lower bounds; ReplyText can overlap "
            "projection/envelope bodies; sqlite may already be inside the malloc zone; "
            "malloc zone allocated includes free capacity. Do not sum these with RSS or footprint."
        ),
    }


def summarize(trace: dict) -> dict:
    records = trace["records"]
    if not records:
        raise ValueError("empty feature trace")
    phases = {record["phase"] for record in records}
    last = {phase: snapshot(next(record for record in reversed(records)
                                 if record["phase"] == phase)) for phase in phases}
    first = snapshot(records[0])
    last_record = snapshot(records[-1])
    return {"schema": "rss-census-feature-trace-summary-v1",
            "line_count": len(records), "sessions_seen": len({r["session_id"] for r in records}),
            "phase_counts": trace["phase_counts"], "first": first, "last": last_record,
            "last_by_phase": last,
            "last_minus_first_default_zone_in_use_bytes":
                last_record["allocator_default_zone_in_use_bytes"] -
                first["allocator_default_zone_in_use_bytes"],
            "last_minus_first_default_zone_allocated_bytes":
                last_record["allocator_default_zone_allocated_bytes"] -
                first["allocator_default_zone_allocated_bytes"]}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace-summary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = summarize(json.loads(args.trace_summary.read_text()))
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps({key: result[key] for key in
                      ("line_count", "sessions_seen", "phase_counts",
                       "last_minus_first_default_zone_in_use_bytes")}))


if __name__ == "__main__":
    main()
