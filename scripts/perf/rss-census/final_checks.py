#!/usr/bin/env python3
"""Adapt B's final provenance/arithmetic/cleanup checks to RSS census raw data.

The original B checker is retained alongside the output. This version checks
the actual contenders and workload identities here; it makes no quiet-window
or complete-census claim when those conditions were not met.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

from measurements import EXPECTED
from run_seal import load_output, unique
from reconcile import check_document

H = Path("/Users/rizzist/Developer/haiderharness")
POLICY = H / "state/evidence/973-accounts-ux/10-verify3-opus/loopback-only.sb"
RELEASE = H / "state/evidence/releases"


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def read(path: Path) -> dict:
    return json.loads(path.read_text(), object_pairs_hook=unique)


def quiet_request_not_owned(raw: Path, marker: Path) -> bool:
    """Only this census request can make its cleanup check fail."""
    if not marker.exists():
        return True
    close = raw / "quiet-close-new.json"
    if close.exists():
        identity = read(close)
        if not identity.get("owned"):
            return True
        request_id = identity["request_id"]
    else:
        # The request copy survives a worker crash before the close record.
        request_copy = raw / "quiet-request-copy.txt"
        if not request_copy.exists():
            return True
        copied_fields = dict(line.split("=", 1) for line in request_copy.read_text().splitlines()
                             if "=" in line)
        request_id = copied_fields.get("request_id")
        if not request_id:
            return marker.read_text() != request_copy.read_text()
    fields = dict(line.split("=", 1) for line in marker.read_text().splitlines()
                  if "=" in line)
    return fields.get("request_id") != request_id


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    checks: dict[str, object] = {}
    document = load_output(args.raw / "census-cells.json", "main")
    check_document(document)
    identity = read(args.raw.parent / "build-identity.json")
    base_build = identity["builds"].get("base")
    versions = ["971", "972"]
    if any(role["arm"] == "973" for role in document["plan"]):
        if base_build is None:
            raise ValueError("973 raw runs exist without a BASE build identity")
        versions.append("973")
        EXPECTED["973"] = {name: row["sha256"]
                           for name, row in base_build["binaries"].items()}
        checks["973_base_source"] = (
            base_build["source_commit"] == "58e85f97dc70f37ef088b7e89dbd26cf02ed2e04"
            and base_build["source_tree"] == "b43b8597377e070c6734743aacda27e5ea486bb1"
            and base_build["features"] == "default"
            and base_build["build_exit_code"] == 0)
    for version in versions:
        if version == "973":
            directory = Path(base_build["binaries"]["haider"]["stash_path"]).parent
        else:
            directory = RELEASE / f"rel-0.0.{version}/payload/haider-v0.0.{version}-aarch64-apple-darwin-split"
        checks[f"{version}_binary_hashes"] = {name: digest(directory / name) == sha
                                               for name, sha in EXPECTED[version].items()}
        plan = [role for role in document["plan"] if role["arm"] == version]
        checks[f"{version}_measurement_identity_and_counts"] = (
            {p["scenario"] for p in plan} == {"r1", "r2", "conformance", "warm", "r8", "r9", "tui", "r11"}
            and all(p["builds"] == EXPECTED[version] and not p.get("error")
                    and p["repeats"] == (21 if p["scenario"] == "r2" else 5)
                    and all(o["status"] == "ok" for o in p["observations"]) for p in plan)
            and not any(f"-{version}-" in key for key in document["unavailable"])
            and not any("unavailable" in part for row in document["timing"][version].values() for part in row))
    checked = subprocess.run([sys.executable, str(Path(__file__).with_name("reconcile.py")),
                              str(args.raw / "census-cells.json")], capture_output=True, text=True)
    mutant = read(args.raw / "mutation-result.json")
    checks["reconciliation"] = checked.returncode == 0
    checks["mutation_rejected"] = mutant["exit_code"] != 0 and "reconciliation FAIL" in mutant["stderr"]
    qa_rc = args.raw / "qa-gate-test.rc"
    if not qa_rc.exists():
        qa_rc = args.raw / "region-qa-gate-test.rc"
    helper_rc = args.raw / "region-helper-compile.rc"
    if not helper_rc.exists():
        helper_rc = args.raw / "region-helper-build.rc"
    checks["qa_gate_tests"] = qa_rc.read_text().strip() == "0"
    checks["helper_strict_build"] = helper_rc.read_text().strip() == "0"
    checks["quiet_request_not_owned"] = quiet_request_not_owned(args.raw, H / "state/quiet-request")
    def all_true(value: object) -> bool:
        return all(all_true(item) for item in value.values()) if isinstance(value, dict) else value is True
    report = {"schema": "rss-census-final-checks-v1", "adapted_from":
              str(args.raw / "final-checks-b-original.py"), "checks": checks,
              "all_checks_passed": all_true(checks), "reconcile_stdout": checked.stdout,
              "reconcile_stderr": checked.stderr}
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"all_checks_passed": report["all_checks_passed"], "checks": checks}, indent=2))
    return 0 if report["all_checks_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
