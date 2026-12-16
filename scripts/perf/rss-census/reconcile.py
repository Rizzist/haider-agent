#!/usr/bin/env python3
"""Fail closed on additive RSS-census cells and explained deltas.

The input is a JSON object with ``cells`` and ``deltas`` arrays. Every entry
uses integer bytes throughout. ``rss_regions`` partitions RSS by disjoint
regions; ``footprint_bridge`` partitions RSS into physical footprint and the
remaining RSS. Region and subsystem diagnostics may be attached under
``non_additive`` but never enter the sum.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

MIB = 1 << 20
BASES = {"rss_regions", "footprint_bridge", "footprint_components", "private_plus_shared_envelope",
         "malloc_zone_rss", "malloc_zone_footprint", "subsystem_delta", "two_process_sum"}
REGION_NAMES = {
    "image_text", "other_images", "malloc", "stacks", "sqlite_shm", "other_regions"
}
BRIDGE_NAMES = {"physical_footprint", "rss_minus_footprint"}
PRIVATE_NAMES = {"private_image", "private_malloc", "private_stacks", "private_sqlite_shm", "private_other"}


class ReconciliationError(ValueError):
    pass


def _integer(value: object, label: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ReconciliationError(f"{label}: expected integer bytes")
    return value


def check_entry(entry: dict, *, delta: bool = False) -> None:
    name = str(entry.get("id", "<missing id>"))
    total = _integer(entry.get("total_bytes"), f"{name}.total_bytes")
    residual = _integer(entry.get("residual_bytes"), f"{name}.residual_bytes")
    basis = entry.get("basis")
    if not isinstance(basis, str) or basis not in BASES:
        raise ReconciliationError(f"{name}: unknown additive basis {basis!r}")
    if delta is not entry.get("is_delta", False):
        raise ReconciliationError(f"{name}: delta designation disagrees with array")
    components = entry.get("components")
    if not isinstance(components, list) or not components:
        raise ReconciliationError(f"{name}: components missing")
    seen: set[str] = set()
    sum_bytes = 0
    for component in components:
        if not isinstance(component, dict):
            raise ReconciliationError(f"{name}: component is not an object")
        label = component.get("name")
        if not isinstance(label, str) or not label or label in seen:
            raise ReconciliationError(f"{name}: duplicate or invalid component {label!r}")
        seen.add(label)
        amount = _integer(component.get("bytes"), f"{name}.{label}.bytes")
        if not delta and amount < 0:
            raise ReconciliationError(f"{name}: negative absolute component {label}")
        sum_bytes += amount
    if basis == "rss_regions" and not seen <= REGION_NAMES:
        raise ReconciliationError(f"{name}: RSS region basis contains overlapping counter")
    if basis == "footprint_bridge" and seen != BRIDGE_NAMES:
        raise ReconciliationError(f"{name}: footprint bridge must have both disjoint terms")
    if basis == "footprint_components" and not (
        seen <= PRIVATE_NAMES or (not delta and seen == {"tui_private_unattributed"}
                                  and entry.get("row") == "R10")
    ):
        raise ReconciliationError(f"{name}: invalid or overlapping footprint components")
    if basis == "subsystem_delta" and (
        not delta or seen not in ({"measured_subsystem_delta"}, {"heap"})
    ):
        raise ReconciliationError(f"{name}: invalid or overlapping subsystem delta")
    if basis == "private_plus_shared_envelope" and (
        "shared_file_envelope" not in seen or not seen <= (PRIVATE_NAMES | {"shared_file_envelope"})
    ):
        raise ReconciliationError(f"{name}: private/shared basis contains an overlapping counter")
    if basis in {"malloc_zone_rss", "malloc_zone_footprint"}:
        other = "other_rss" if basis == "malloc_zone_rss" else "other_footprint"
        if seen != {"zone_live_allocated", "zone_free_but_resident", other}:
            raise ReconciliationError(f"{name}: malloc zone basis must have disjoint live/free/other terms")
    if basis == "two_process_sum" and (seen != {"tui_process", "daemon_process"}
            or entry.get("processes") != 2 or entry.get("combined_method") != "simultaneous_sample"):
        raise ReconciliationError(f"{name}: process sum requires two simultaneous process contributions")
    if sum_bytes + residual != total:
        raise ReconciliationError(
            f"{name}: {sum_bytes} components + {residual} residual != {total} total"
        )
    if not delta and total < 0:
        raise ReconciliationError(f"{name}: negative absolute total")
    status = entry.get("status")
    threshold = max(MIB, abs(total) * 0.05)
    if abs(residual) > threshold:
        if status != "UNRESOLVED" or not entry.get("reason") or not entry.get("next_measurement"):
            raise ReconciliationError(f"{name}: residual exceeds threshold without resolution plan")
    elif status not in {"RECONCILED", "UNRESOLVED"}:
        raise ReconciliationError(f"{name}: missing status")
    non_additive = entry.get("non_additive", {})
    if not isinstance(non_additive, dict) or seen & non_additive.keys():
        raise ReconciliationError(f"{name}: non-additive counter entered the sum")
    if not delta:
        n = _integer(entry.get("n"), f"{name}.n")
        spread = _integer(entry.get("spread_bytes"), f"{name}.spread_bytes")
        if n < 1 or spread < 0:
            raise ReconciliationError(f"{name}: invalid sample count or spread")
        if entry.get("metric") == "rss_peak_bytes" and entry.get("peak_source") not in {
            "sampled", "wait4_high_water"
        }:
            raise ReconciliationError(f"{name}: sampled/kernel peak source unspecified")
        if entry.get("peak_source") == "wait4_high_water" and entry.get("peak_scope") not in {
            "reaped_launch_tree_max_hwm", "process_self_hwm"
        }:
            raise ReconciliationError(f"{name}: kernel high-water process/descendant scope unspecified")
        if entry.get("launch_mode") not in {"exec_idle", "one_shot", "persistent", "tui_attached"}:
            raise ReconciliationError(f"{name}: launch mode unspecified")
        if entry.get("processes") == 2 and entry.get("combined_method") != "simultaneous_sample":
            raise ReconciliationError(f"{name}: two-process value is not simultaneous")
        if entry.get("row") == "R8":
            if entry.get("close_mode") != "native_rpc" or entry.get("width") not in {1, 2, 4, 8}:
                raise ReconciliationError(f"{name}: concurrency width/close mode is invalid")
        if entry.get("row") in {"R5", "R6", "R7"} and entry.get("sample_offset_s") not in {4.5, 5, 6, 15, 60}:
            raise ReconciliationError(f"{name}: idle timer sampling offset missing")
        if entry.get("row") == "R3" and entry.get("reply_bytes") != 1_114_112:
            raise ReconciliationError(f"{name}: large reply shape mismatch")
        if entry.get("row") == "R10" and entry.get("transcript_rows") not in {1000, 50000}:
            raise ReconciliationError(f"{name}: transcript row count missing")
        if entry.get("row") == "R11" and not isinstance(entry.get("image_bytes"), int):
            raise ReconciliationError(f"{name}: image size missing")
        if not entry.get("binary_sha256"):
            raise ReconciliationError(f"{name}: binary identity missing")
        if "instrumentation_overhead_bytes" not in entry:
            raise ReconciliationError(f"{name}: instrumentation overhead unreported")


def check_document(document: dict) -> None:
    if document.get("schema") != "rss-census-v1":
        raise ReconciliationError("schema must be rss-census-v1")
    entries = document.get("cells")
    deltas = document.get("deltas")
    if not isinstance(entries, list) or not isinstance(deltas, list):
        raise ReconciliationError("cells and deltas must be arrays")
    ids: set[str] = set()
    for delta, rows in ((False, entries), (True, deltas)):
        for entry in rows:
            if not isinstance(entry, dict):
                raise ReconciliationError("entry is not an object")
            name = entry.get("id")
            if not isinstance(name, str) or not name or name in ids:
                raise ReconciliationError(f"duplicate or missing id {name!r}")
            ids.add(name)
            check_entry(entry, delta=delta)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("json", type=Path)
    args = parser.parse_args()
    try:
        document = json.loads(args.json.read_text())
        check_document(document)
    except (OSError, json.JSONDecodeError, ReconciliationError) as error:
        parser.exit(1, f"reconciliation FAIL: {error}\n")
    print(f"reconciliation PASS: {len(document['cells'])} cells, {len(document['deltas'])} deltas")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
