#!/usr/bin/env python3
"""Extract the existing opt-in haider_retention JSON stream without content."""

from __future__ import annotations

import argparse
from collections import Counter
import json
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    records = [json.loads(line.split("haider_retention ", 1)[1])
               for line in args.log.read_text(errors="replace").splitlines()
               if "haider_retention " in line]
    if not records:
        raise ValueError("no retention records")
    phases = Counter(record["phase"] for record in records)
    last = {phase: next(record for record in reversed(records) if record["phase"] == phase)
            for phase in phases}
    first_release = next((index for index, record in enumerate(records)
                          if record["phase"] == "released"), None)
    last_compact = max(index for index, record in enumerate(records)
                       if record["phase"] == "compacted")
    summary = {"schema": "rss-census-retention-trace-v1", "source_log": str(args.log),
               "estimate_notice": "prompt retained_heap_bytes counters are allocation estimates, not malloc in-use or resident bytes",
               "line_count": len(records), "phase_counts": dict(phases),
               "sessions": len({record["session_id"] for record in records}),
               "first_released_index": first_release, "last_compacted_index": last_compact,
               "releases_before_final_compaction": sum(record["phase"] == "released"
                                                       for record in records[:last_compact]),
               "last_by_phase": last, "records": records}
    args.output.write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({key: summary[key] for key in ("line_count", "phase_counts", "sessions",
                                                  "releases_before_final_compaction")}))


if __name__ == "__main__":
    main()
