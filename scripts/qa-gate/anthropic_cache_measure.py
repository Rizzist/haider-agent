#!/usr/bin/env python3
"""Tabulate recording-fake Anthropic cache counters, preserving every request.

Generate captures with HAIDER_CACHE_EVIDENCE_DIR and the provider's
scripted_eight_and_forty_turn_anthropic_cache_accounting test. These counters
use deterministic byte/4 units; they are not live-provider tokenization.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path


def summarize(records: list[dict]) -> dict:
    totals = {key: sum(row["usage"][key] for row in records)
              for key in ("logical", "read", "write", "fresh")}
    if totals["logical"] != totals["read"] + totals["write"] + totals["fresh"]:
        raise ValueError("cache accounting does not conserve logical input")
    turns = []
    previous_end = 0
    busts = 0
    for row in records:
        usage = row["usage"]
        bust = int(previous_end > 0 and usage["read"] < previous_end)
        busts += bust
        previous_end = usage["read"] + usage["write"]
        if row.get("step") == "unchanged-retry" and usage["write"]:
            raise ValueError(f"unchanged request created cache tokens: {row['ordinal']}")
        turn = row.get("turn", row["ordinal"] // 2 + 1)
        while len(turns) < turn:
            turns.append({"turn": len(turns) + 1, "requests": 0, "logical": 0,
                          "read": 0, "write": 0, "fresh": 0, "busts": 0})
        item = turns[turn - 1]
        item["requests"] += 1
        item["busts"] += bust
        for key in totals:
            item[key] += usage[key]
    return {"requests": len(records), "turns": turns, "totals": totals,
            "history_busts": busts,
            "eligible_read_fraction": totals["read"] / (totals["read"] + totals["write"]),
            "logical_read_fraction": totals["read"] / totals["logical"]}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", nargs="+", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    reports = {str(path): summarize(json.loads(path.read_text())) for path in args.captures}
    args.output.write_text(json.dumps(reports, indent=2) + "\n")
    print("| Capture | Requests | Creation | Read | Eligible read fraction | History busts |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for path, report in reports.items():
        total = report["totals"]
        print(f"| {Path(path).name} | {report['requests']} | {total['write']} | "
              f"{total['read']} | {report['eligible_read_fraction']:.4f} | {report['history_busts']} |")
    for path, report in reports.items():
        print(f"\n{path}\n")
        print("| Turn | Requests | Logical | Creation | Read | Fresh | History busts |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        for turn in report["turns"]:
            print("| " + " | ".join(str(turn[key]) for key in
                  ("turn", "requests", "logical", "write", "read", "fresh", "busts")) + " |")


if __name__ == "__main__":
    main()
