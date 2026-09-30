#!/usr/bin/env python3
"""Turn raw census repetitions into mechanically checked additive cells.

This deliberately preserves unknowns: a peak without a synchronous region
snapshot gets a footprint bridge if both counters were sampled together, or
an explicit unresolved residual. It never imports the historical B values.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics

from reconcile import check_document, MIB


def middle(values: list[int]) -> tuple[int, int]:
    median = int(statistics.median(values))
    return median, int(statistics.median(abs(value - median) for value in values))


def base(name: str, row: str, version: str, metric: str, values: list[int], sha: str,
         mode: str, **extra: object) -> dict:
    total, spread = middle(values)
    return dict(id=f"{row}-{version}-{name}-{metric}", row=row, contender=version,
                metric=metric, total_bytes=total, n=len(values), spread_bytes=spread,
                binary_sha256=sha, launch_mode=mode,
                instrumentation_overhead_bytes="not measured; diagnostic region snapshots excluded from primary peaks",
                **extra)


def unresolved(cell: dict, why: str, next_measurement: str) -> dict:
    cell.update(basis="rss_regions", components=[{"name": "other_regions", "bytes": 0}],
                residual_bytes=cell["total_bytes"], status="UNRESOLVED", reason=why,
                next_measurement=next_measurement)
    return cell


def bridge(cell: dict, footprint: int, *, caveat: str | None = None) -> dict:
    cell.update(basis="footprint_bridge", components=[
        {"name": "physical_footprint", "bytes": footprint},
        {"name": "rss_minus_footprint", "bytes": cell["total_bytes"] - footprint},
    ], residual_bytes=0, status="UNRESOLVED" if caveat else "RECONCILED")
    if caveat:
        cell.update(reason=caveat, next_measurement="Take synchronous heap/region snapshot at the peak")
    return cell


def private(cell: dict, snap: dict, footprint_only: bool = False) -> dict:
    mapping = {"image_text": "private_image", "other_images": "private_image",
               "malloc": "private_malloc", "stacks": "private_stacks",
               "sqlite_shm": "private_sqlite_shm", "other_regions": "private_other"}
    components: dict[str, int] = {}
    for key, value in snap["private_components_bytes"].items():
        components[mapping[key]] = components.get(mapping[key], 0) + value
    if not footprint_only:
        components["shared_file_envelope"] = cell["total_bytes"] - snap["rusage_v6"]["footprint_bytes"]
    cell["basis"] = "footprint_components" if footprint_only else "private_plus_shared_envelope"
    cell["components"] = [{"name": key, "bytes": value} for key, value in components.items()]
    cell["residual_bytes"] = cell["total_bytes"] - sum(components.values())
    cell["non_additive"] = {"raw_region_resident_sum_bytes": snap["region_resident_sum_bytes"],
                            "malloc_tags_resident_bytes": snap["malloc_tags_resident_bytes"]}
    limit = max(MIB, int(abs(cell["total_bytes"]) * .05))
    if abs(cell["residual_bytes"]) > limit:
        cell.update(status="UNRESOLVED", reason="libproc private region sum misses process-owned pages",
                    next_measurement="Inspect full vmmap/private summary on this exact PID and correlate allocator zones")
    else:
        cell["status"] = "RECONCILED"
    return cell


def representative(snaps: list[dict], field: str) -> dict:
    target, _ = middle([snap["rusage_v6"][field] for snap in snaps])
    return min(snaps, key=lambda snap: abs(snap["rusage_v6"][field] - target))


def add_snapshot(cells: list[dict], name: str, row: str, version: str,
                 snaps: list[dict], sha: str, mode: str, **extra: object) -> None:
    for metric, field, fp in (("rss_settled_bytes", "rss_bytes", False),
                              ("footprint_bytes", "footprint_bytes", True)):
        values = [snap["rusage_v6"][field] for snap in snaps]
        cell = base(name, row, version, metric, values, sha, mode, **extra)
        private(cell, representative(snaps, field), fp)
        cells.append(cell)


def load(path: Path) -> dict:
    return json.loads(path.read_text())


def add_tui_pair(cells: list[dict], report: dict, row: str, version: str,
                 tui_sha: str, daemon_sha: str, **extra: object) -> None:
    """Keep the two process contributions from the same sampler iteration."""
    runs = report["rows"]
    for run in runs:
        for sample in run["tui"]["samples"]:
            for metric in ("rss", "footprint"):
                if sample[f"combined_{metric}_bytes"] != (
                        sample[f"{metric}_bytes"] + sample[f"companion_{metric}_bytes"]):
                    raise ValueError("combined TUI value disagrees with same-iteration process counters")
    peaks = [max(run["tui"]["samples"], key=lambda sample: sample["combined_rss_bytes"])
             for run in runs]
    settled = [run["tui"]["samples"][-1] for run in runs]
    for metric, samples, field, tui_field, daemon_field in (
        ("rss_peak_bytes", peaks, "combined_rss_bytes", "rss_bytes", "companion_rss_bytes"),
        ("rss_settled_bytes", settled, "combined_rss_bytes", "rss_bytes", "companion_rss_bytes"),
        ("footprint_bytes", settled, "combined_footprint_bytes", "footprint_bytes", "companion_footprint_bytes"),
    ):
        cell = base("tui-daemon-combined", row, version, metric,
                    [sample[field] for sample in samples], tui_sha, "tui_attached",
                    processes=2, combined_method="simultaneous_sample", **extra)
        if metric == "rss_peak_bytes":
            cell["peak_source"] = "sampled"
        chosen = min(samples, key=lambda sample: abs(sample[field] - cell["total_bytes"]))
        cell.update(basis="two_process_sum", components=[
            {"name": "tui_process", "bytes": chosen[tui_field]},
            {"name": "daemon_process", "bytes": chosen[daemon_field]},
        ], residual_bytes=0, status="UNRESOLVED",
            reason="process contributions are synchronous; subsystem ownership at this pair peak is not captured",
            next_measurement="capture both processes' region/allocator counters at the combined peak",
            non_additive={"daemon_binary_sha256": daemon_sha,
                          "pair_read_span_ns": chosen["pair_read_span_ns"]})
        # For even n the median can lie between observations; keep the signed bridge explicit.
        cell["residual_bytes"] = cell["total_bytes"] - sum(p["bytes"] for p in cell["components"])
        cells.append(cell)
    add_snapshot(cells, "daemon-tui-attached", row, version,
                 [run["tui"]["daemon_settled"] for run in runs], daemon_sha,
                 "tui_attached", **extra)
    for process_name, field, footprint_field, binary_sha in (
        ("tui-paired", "rss_bytes", "footprint_bytes", tui_sha),
        ("daemon-tui-attached", "companion_rss_bytes", "companion_footprint_bytes", daemon_sha),
    ):
        samples = [max(run["tui"]["samples"], key=lambda sample: sample[field]) for run in runs]
        cell = base(process_name, row, version, "rss_peak_bytes",
                    [sample[field] for sample in samples], binary_sha, "tui_attached",
                    peak_source="sampled", **extra)
        chosen = min(samples, key=lambda sample: abs(sample[field] - cell["total_bytes"]))
        cells.append(bridge(cell, chosen[footprint_field],
                            caveat="paired TUI run peak lacks same-time subsystem capture"))
    add_snapshot(cells, "tui-paired", row, version,
                 [run["tui"]["settled"] for run in runs], tui_sha,
                 "tui_attached", **extra)


def materialize(raw: Path) -> dict:
    cells: list[dict] = []
    deltas: list[dict] = []
    versions = [version for version in ("971", "972", "973")
                if (raw / f"r1-{version}-n5/report.json").exists()]
    for version in versions:
        r1 = load(raw / f"r1-{version}-n5/report.json")
        sha = r1["binary_hashes_after"]["haiderd"]
        client_sha = r1["binary_hashes_after"]["haider"]
        runs = r1["runs"]
        peaks = [max(run["samples"], key=lambda sample: sample["rss_bytes"]) for run in runs]
        cell = base("daemon", "R1", version, "rss_peak_bytes",
                    [sample["rss_bytes"] for sample in peaks], sha, "exec_idle", peak_source="sampled")
        median_peak = representative([{"rusage_v6": {"rss_bytes": sample["rss_bytes"]},
                                       "sample": sample} for sample in peaks], "rss_bytes")["sample"]
        cells.append(bridge(cell, median_peak["footprint_bytes"],
                            caveat="same-time RSS/footprint bridge lacks heap subdivision"))
        add_snapshot(cells, "daemon-2s", "R1", version,
                     [run["snapshots"]["2s"] for run in runs], sha, "exec_idle")
        add_snapshot(cells, "daemon-10s", "R1", version,
                     [run["snapshots"]["10s"] for run in runs], sha, "exec_idle")

        r2 = load(raw / f"r2-{version}.json")
        for name, key in (("client", "client_peak_rss_kib"), ("daemon", "daemon_peak_rss_kib"),
                          ("combined", "combined_peak_rss_kib")):
            values = [int(sample[key]) * 1024 for sample in r2["samples"]]
            extra = {"peak_source": "sampled", "processes": 2,
                     "combined_method": "simultaneous_sample"} if name == "combined" else {"peak_source": "sampled"}
            cell = base(name, "R2", version, "rss_peak_bytes", values,
                        client_sha if name == "client" else sha, "one_shot", **extra)
            if name == "combined":
                cell["binary_identities"] = {"daemon": sha, "client": client_sha}
            cells.append(unresolved(cell, "harness v2 samples RSS only; no synchronous footprint or regions",
                                    "Run short-lived daemon/client region snapshots while the turn is active"))

        conf_path = raw / f"conformance-{version}-good/report.json"
        if conf_path.exists():
            conf = load(conf_path)
            for case_name in sorted(conf["rounds"][0]["no_tool"]):
                cases = [round_data["no_tool"][case_name] for round_data in conf["rounds"]]
                values = [int(case["evidence"]["peak_rss_bytes"]) for case in cases]
                no_tool = base(f"client-conformance-{case_name}", "R2", version,
                               "rss_peak_bytes", values, conf["original_sha256_after"],
                               "one_shot", peak_source="wait4_high_water",
                               peak_scope="reaped_launch_tree_max_hwm",
                               peak_owner="UNRESOLVED",
                               binary_identities={"launch_root": client_sha, "daemon": sha},
                               diagnostic_only=True,
                               conformance_statuses=[case["status"] for case in cases])
                cells.append(unresolved(no_tool,
                                        "Darwin wait4 can include reaped descendants; process owner and synchronous footprint/regions are unknown",
                                        "Capture a live region/footprint snapshot of this exact no-tool case"))
            peaks = [int(r["large_reply"]["evidence"]["peak_rss_bytes"]) for r in conf["rounds"]]
            cell = base("client", "R3", version, "rss_peak_bytes", peaks,
                        conf["original_sha256_after"], "one_shot", peak_source="wait4_high_water",
                        peak_scope="reaped_launch_tree_max_hwm", peak_owner="UNRESOLVED",
                        binary_identities={"launch_root": client_sha, "daemon": sha},
                        reply_bytes=1_114_112)
            cells.append(unresolved(cell, "Darwin wait4 launch-tree high water has no identified process owner or synchronous heap/region snapshot",
                                    "Arm a 10 ms region sampler on a repeated large-reply case"))

        diagnostic = raw / f"m1-{version}-retained/attribution.json"
        if diagnostic.exists():
            m1 = load(diagnostic)
            snap = m1["regions"]
            cell = base("daemon-region-diagnostic", "R3", version, "rss_region_capture_bytes",
                        [snap["rusage_v6"]["rss_bytes"]], m1["binary_sha256"],
                        "one_shot", reply_bytes=1_114_112)
            cell["diagnostic_only"] = True
            cells.append(private(cell, snap))

        warm_path = raw / f"warm-{version}-n5/report.json"
        if warm_path.exists():
            warm = load(warm_path)
            wrows = warm["rows"]
            peak_values = [max(int(t["daemon_peak_rss_kib"]) for t in run["turns"]) * 1024
                           for run in wrows]
            peak = base("daemon", "R4", version, "rss_peak_bytes", peak_values, sha,
                        "persistent", peak_source="sampled")
            cells.append(unresolved(peak, "turn sampler has no same-time footprint or regions",
                                    "Repeat warm turn with synchronous peak region and footprint sample"))
            for name, field in (("client", "client_peak_rss_kib"),
                                ("combined", "combined_simultaneous_peak_rss_kib")):
                values = [max(int(turn[field]) for turn in run["turns"]) * 1024 for run in wrows]
                extra = {"processes": 2, "combined_method": "simultaneous_sample",
                         "binary_identities": {"daemon": sha, "client": client_sha}} if name == "combined" else {}
                cell = base(name, "R4", version, "rss_peak_bytes", values,
                            client_sha if name == "client" else sha, "persistent",
                            peak_source="sampled", **extra)
                cells.append(unresolved(cell, "warm turn sampler has no same-time footprint or regions",
                                        "capture both process footprints in the warm sampler iteration"))
            for row, offset in (("R4", "0"), ("R5", "5"), ("R6", "15"), ("R7", "60")):
                snaps = [run["snapshots"][offset] for run in wrows]
                extra = {"sample_offset_s": float(offset)} if row != "R4" else {}
                add_snapshot(cells, f"daemon-{offset}s", row, version, snaps, sha, "persistent", **extra)
            for offset in ("4.5", "6"):
                add_snapshot(cells, f"daemon-{offset}s", "R5", version,
                             [run["snapshots"][offset] for run in wrows], sha,
                             "persistent", sample_offset_s=float(offset))

        r8_path = raw / f"r8-{version}-n5/report.json"
        if r8_path.exists():
            r8 = load(r8_path)
            sha = r8["sha256_after"]
            for width in (1, 2, 4, 8):
                runs = [run for run in r8["runs"] if run["width"] == width]
                peaks = [max(run["samples"], key=lambda sample: sample["rss_bytes"]) for run in runs]
                peak = base(f"daemon-w{width}", "R8", version, "rss_peak_bytes",
                            [sample["rss_bytes"] for sample in peaks], sha, "persistent",
                            peak_source="sampled", close_mode="native_rpc", width=width)
                median_peak = representative([{"rusage_v6": {"rss_bytes": sample["rss_bytes"]},
                                               "sample": sample} for sample in peaks], "rss_bytes")["sample"]
                cells.append(bridge(peak, median_peak["footprint_bytes"],
                                    caveat="in-flight peak has no synchronous subsystem snapshot"))
                for name, field in (("post-turn", "post_turn"), ("post-close", "post_close")):
                    add_snapshot(cells, f"daemon-w{width}-{name}", "R8", version,
                                 [run[field] for run in runs], sha, "persistent",
                                 close_mode="native_rpc", width=width)

        tui_sha = r1["binary_hashes_after"]["haider-tui"]
        for pair_row in ("R9", "R11"):
            pair_path = raw / f"{pair_row.lower()}-{version}-paired-n5/report.json"
            full_timing_pair = raw / f"{pair_row.lower()}-{version}-paired-v2-n5/report.json"
            if full_timing_pair.exists():
                pair_path = full_timing_pair
            if pair_path.exists():
                report = load(pair_path)
                extra = {"image_bytes": report["rows"][0]["png"]["bytes"]} if pair_row == "R11" else {}
                expected_daemon = str(Path(report["binary"]).parent / "haiderd")
                if (not report["hashes_unchanged"] or any(
                        run["tui"]["daemon_settled"]["binary"] != expected_daemon
                        for run in report["rows"])):
                    raise ValueError("paired TUI binary identity changed")
                add_tui_pair(cells, report, pair_row, version,
                             report["sha256_after"], report.get("daemon_sha256_after", sha), **extra)
        live_tui_path = raw / f"r9-{version}-n5/report.json"
        if live_tui_path.exists():
            live = load(live_tui_path)
            lruns = live["rows"]
            peaks = [max(run["tui"]["samples"], key=lambda sample: sample["rss_bytes"])
                     for run in lruns]
            peak = base("tui-live", "R9", version, "rss_peak_bytes",
                        [sample["rss_bytes"] for sample in peaks], tui_sha, "tui_attached",
                        peak_source="sampled")
            median_peak = representative([{"rusage_v6": {"rss_bytes": sample["rss_bytes"]},
                                           "sample": sample} for sample in peaks], "rss_bytes")["sample"]
            cells.append(bridge(peak, median_peak["footprint_bytes"],
                                caveat="live TUI peak lacks synchronous subsystem snapshot"))
            add_snapshot(cells, "tui-live", "R9", version,
                         [run["tui"]["settled"] for run in lruns], tui_sha, "tui_attached")
        for count in (1000, 50000):
            tui_path = raw / f"tui-{version}-{count}/summary.json"
            if not tui_path.exists():
                continue
            tui = load(tui_path)
            samples = tui["samples"]
            if all("rss_census_samples_path" in sample for sample in samples):
                peak_samples = [max(load(Path(sample["rss_census_samples_path"])),
                                    key=lambda value: value["rss_bytes"])
                                for sample in samples]
                peak = base(f"tui-{count}-rows", "R10", version, "rss_peak_bytes",
                            [sample["rss_bytes"] for sample in peak_samples], tui_sha,
                            "tui_attached", peak_source="sampled", transcript_rows=count)
                median_peak = representative([{"rusage_v6": {"rss_bytes": sample["rss_bytes"]},
                                               "sample": sample} for sample in peak_samples], "rss_bytes")["sample"]
                cells.append(bridge(peak, median_peak["footprint_bytes"],
                                    caveat="replay TUI peak lacks synchronous subsystem snapshot"))
            values = [int(sample["resident_bytes"]) for sample in samples]
            cell = base(f"tui-{count}-rows", "R10", version, "rss_settled_bytes",
                        values, tui_sha, "tui_attached", transcript_rows=count)
            median_rss, _ = middle(values)
            corresponding = min(samples, key=lambda sample: abs(sample["resident_bytes"] - median_rss))
            cells.append(bridge(cell, int(corresponding["phys_footprint_bytes"]),
                                caveat="TUI replay probe did not capture heap/region owners"))
            fp = base(f"tui-{count}-rows", "R10", version, "footprint_bytes",
                      [int(sample["phys_footprint_bytes"]) for sample in samples],
                      tui_sha, "tui_attached", transcript_rows=count)
            fp.update(basis="footprint_components", components=[
                {"name": "tui_private_unattributed", "bytes": fp["total_bytes"]}],
                residual_bytes=0, status="UNRESOLVED",
                reason="TUI replay probe did not capture private region/allocator owners",
                next_measurement="Capture libproc regions and allocator statistics while TUI is settled")
            cells.append(fp)
        image_tui_path = raw / f"r11-{version}-n5/report.json"
        if image_tui_path.exists():
            image = load(image_tui_path)
            iruns = image["rows"]
            peaks = [max(run["tui"]["samples"], key=lambda sample: sample["rss_bytes"])
                     for run in iruns]
            peak = base("tui-image", "R11", version, "rss_peak_bytes",
                        [sample["rss_bytes"] for sample in peaks], tui_sha, "tui_attached",
                        peak_source="sampled", image_bytes=49172)
            median_peak = representative([{"rusage_v6": {"rss_bytes": sample["rss_bytes"]},
                                           "sample": sample} for sample in peaks], "rss_bytes")["sample"]
            cells.append(bridge(peak, median_peak["footprint_bytes"],
                                caveat="image TUI peak lacks synchronous subsystem snapshot"))
            add_snapshot(cells, "tui-image", "R11", version,
                         [run["tui"]["settled"] for run in iruns], tui_sha,
                         "tui_attached", image_bytes=49172)
    by_id = {cell["id"]: cell for cell in cells}

    def delta(name: str, left: dict, right: dict, divisor: int = 1) -> dict:
        amount = (right["total_bytes"] - left["total_bytes"]) // divisor
        if (right["total_bytes"] - left["total_bytes"]) % divisor:
            raise ValueError(f"noninteger per-session slope: {name}")
        if left["basis"] == right["basis"] and left["basis"] in {
            "footprint_bridge", "private_plus_shared_envelope"
        }:
            old = {v["name"]: v["bytes"] for v in left["components"]}
            new = {v["name"]: v["bytes"] for v in right["components"]}
            components = [{"name": key, "bytes": (new[key] - old[key]) // divisor}
                          for key in old]
            for key in old:
                if (new[key] - old[key]) % divisor:
                    raise ValueError(f"noninteger component slope: {name}/{key}")
            basis = left["basis"]
            residual = amount - sum(c["bytes"] for c in components)
        else:
            basis = "subsystem_delta"
            components = [{"name": "measured_subsystem_delta", "bytes": 0}]
            residual = amount
        row = {"id": name, "is_delta": True, "basis": basis,
               "total_bytes": amount, "components": components,
               "n_per_endpoint": min(left["n"], right["n"]),
               "endpoint_mad_sum_bound_bytes": (
                   left["spread_bytes"] + right["spread_bytes"]) // divisor,
               "residual_bytes": residual, "status": "UNRESOLVED",
               "reason": "subsystem ownership at both endpoints has not been measured at the peak",
               "next_measurement": "Take synchronous region and allocator snapshots at both endpoints"}
        if (abs(residual) <= max(MIB, abs(amount) * .05)
                and basis != "subsystem_delta"
                and left["status"] == right["status"] == "RECONCILED"):
            row["status"] = "RECONCILED"
            row.pop("reason")
            row.pop("next_measurement")
        return row

    for older, newer in (("971", "972"), ("972", "973")):
        left = by_id.get(f"R3-{older}-client-rss_peak_bytes")
        right = by_id.get(f"R3-{newer}-client-rss_peak_bytes")
        if left and right:
            deltas.append(delta(f"R3-{older}-to-{newer}-cli-wait4", left, right))
        left = by_id.get(f"R3-{older}-daemon-region-diagnostic-rss_region_capture_bytes")
        right = by_id.get(f"R3-{newer}-daemon-region-diagnostic-rss_region_capture_bytes")
        if left and right:
            deltas.append(delta(f"R3-{older}-to-{newer}-daemon-region-diagnostic", left, right))
    for version in versions:
        for lo, hi in ((2, 4), (4, 8)):
            left = by_id.get(f"R8-{version}-daemon-w{lo}-rss_peak_bytes")
            right = by_id.get(f"R8-{version}-daemon-w{hi}-rss_peak_bytes")
            if left and right:
                deltas.append(delta(f"R8-{version}-marginal-{lo}-to-{hi}", left, right, hi - lo))
            for stage in ("post-turn", "post-close"):
                left = by_id.get(f"R8-{version}-daemon-w{lo}-{stage}-rss_settled_bytes")
                right = by_id.get(f"R8-{version}-daemon-w{hi}-{stage}-rss_settled_bytes")
                if left and right:
                    deltas.append(delta(f"R8-{version}-{stage}-marginal-{lo}-to-{hi}",
                                        left, right, hi - lo))
    for row, name in (("R1", "daemon-10s"), ("R4", "daemon-0s"),
                      ("R5", "daemon-5s"), ("R6", "daemon-15s"),
                      ("R7", "daemon-60s")):
        for older, newer in (("971", "972"), ("972", "973")):
            left = by_id.get(f"{row}-{older}-{name}-rss_settled_bytes")
            right = by_id.get(f"{row}-{newer}-{name}-rss_settled_bytes")
            if left and right:
                deltas.append(delta(f"{row}-{older}-to-{newer}-rss-settled", left, right))
    for version in versions:
        left = by_id.get(f"R10-{version}-tui-1000-rows-rss_settled_bytes")
        right = by_id.get(f"R10-{version}-tui-50000-rows-rss_settled_bytes")
        if left and right:
            deltas.append(delta(f"R10-{version}-1000-to-50000-rss", left, right))
    return {"schema": "rss-census-v1", "cells": cells, "deltas": deltas}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    doc = materialize(args.raw)
    check_document(doc)
    args.output.write_text(json.dumps(doc, indent=2) + "\n")
    print(f"wrote {len(doc['cells'])} checked cells to {args.output}")


if __name__ == "__main__":
    main()
