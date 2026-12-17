#!/usr/bin/env python3
"""Check exact additive means, contrasts and explicit gaps in coverage."""

from __future__ import annotations

import argparse
from fractions import Fraction
from pathlib import Path

from run_seal import load_output
from time_units import ratio

MIB = 1 << 20
BRIDGE_NAMES = {"physical_footprint", "rss_minus_footprint"}
PRIVATE_NAMES = {"private_image", "private_malloc", "private_stacks", "private_sqlite_shm", "private_other"}


class ReconciliationError(ValueError):
    pass


def within_limit(total, residual):
    return abs(residual) * 20 <= max(20 * MIB, abs(total))


def amount(value):
    if type(value) is int:
        return value
    if isinstance(value, str) and "/" in value:
        try:
            exact = Fraction(value)
            if ratio(exact) == value:
                return exact
        except (ValueError, ArithmeticError):
            pass
    raise ReconciliationError("expected integer or exact fractional bytes")


def check_parts(entry, name, total, delta):
    components = entry.get("components")
    if components is None and "components" in entry:
        if (entry.get("status") != "UNRESOLVED" or not entry.get("reason")
                or entry.get("residual_bytes") is not None or "basis" in entry):
            raise ReconciliationError(f"{name}: invalid unavailable breakdown")
        return
    if not isinstance(components, list) or not components:
        raise ReconciliationError(f"{name}: components missing")
    parts = {}
    for component in components:
        if not isinstance(component, dict):
            raise ReconciliationError(f"{name}: component is not an object")
        label = component.get("name")
        if not isinstance(label, str) or not label or label in parts:
            raise ReconciliationError(f"{name}: duplicate or invalid component {label!r}")
        parts[label] = amount(component.get("bytes"))
        if not delta and parts[label] < 0:
            raise ReconciliationError(f"{name}: negative absolute component {label}")

    seen = parts.keys()
    basis = entry.get("basis")
    if not (
        basis == "footprint_bridge" and seen == BRIDGE_NAMES
        or basis == "footprint_components" and seen <= PRIVATE_NAMES
        or basis == "private_plus_shared_envelope" and "shared_file_envelope" in seen
        and len(seen) > 1 and seen <= PRIVATE_NAMES | {"shared_file_envelope"}
        or basis == "two_process_sum" and seen == {"tui_process", "daemon_process"}
        and entry.get("processes") == 2 and entry.get("combined_method") == "simultaneous_sample"
    ):
        raise ReconciliationError(f"{name}: invalid or overlapping components for {basis}")
    non_additive = entry.get("non_additive", {})
    if not isinstance(non_additive, dict) or seen & non_additive.keys():
        raise ReconciliationError(f"{name}: non-additive counter entered the sum")
    residual = amount(entry.get("residual_bytes"))
    if sum(parts.values()) + residual != total:
        raise ReconciliationError(f"{name}: components + residual != {total} total")
    if entry.get("status") != "UNRESOLVED" and (
            entry.get("status") != "RECONCILED" or not within_limit(total, residual)):
        raise ReconciliationError(f"{name}: missing status or unresolved residual")


def endpoints(cell):
    if "endpoints" in cell:
        return cell["endpoints"]
    return [{k: cell[k] for k in ("n", "range_bytes", "binary_sha256")}]


def check_entry(entry: dict, *, delta: bool = False) -> None:
    name = str(entry.get("id", "<missing id>"))
    total = amount(entry.get("total_bytes"))
    if delta is not entry.get("is_delta", False):
        raise ReconciliationError(f"{name}: delta designation disagrees with array")
    check_parts(entry, name, total, delta)
    points = entry.get("endpoints") if delta else [entry]
    if not isinstance(points, list) or delta and len(points) not in (2, 4):
        raise ReconciliationError(f"{name}: missing endpoints")
    for e in points:
        if (not isinstance(e, dict) or type(e.get("n")) is not int or e["n"] < 1
                or type(e.get("range_bytes")) is not int or e["range_bytes"] < 0 or not e.get("binary_sha256")):
            raise ReconciliationError(f"{name}: invalid endpoint identity, count or range")
    if not delta:
        if total < 0:
            raise ReconciliationError(f"{name}: negative absolute total")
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
        if entry.get("row") in {"R5", "R6", "R7"} and entry.get("sample_offset_s") not in {"4.5", "5", "6", "15", "60"}:
            raise ReconciliationError(f"{name}: idle timer sampling offset missing")
        if entry.get("row") == "R3" and entry.get("reply_bytes") != 1_114_112:
            raise ReconciliationError(f"{name}: large reply shape mismatch")
        if entry.get("row") == "R10" and entry.get("transcript_rows") not in {1000, 50000}:
            raise ReconciliationError(f"{name}: transcript row count missing")
        if entry.get("row") == "R11" and not isinstance(entry.get("image_bytes"), int):
            raise ReconciliationError(f"{name}: image size missing")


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
        document = load_output(args.json)
        check_document(document)
    except (OSError, ReconciliationError) as error:
        parser.exit(1, f"reconciliation FAIL: {error}\n")
    print(f"reconciliation PASS: {len(document['cells'])} cells, {len(document['deltas'])} deltas")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
