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

H = Path("/Users/rizzist/Developer/haiderharness")
POLICY = H / "state/evidence/973-accounts-ux/10-verify3-opus/loopback-only.sb"
RELEASE = H / "state/evidence/releases"
EXPECTED = {
    "971": {
        "haider": "6c56d701aa721f6a3200d483d42a0256b7ae60d91a17f7ae91ea049d2695942d",
        "haiderd": "1ad1837aa80c40a7fd6c368f0def574065b98ca38fe23f2ff3347c0b5f094225",
        "haider-tui": "89194c2abcd2dc28c21417c4aebbf3b6296d631fd24820f4fc8102522cd2b517",
    },
    "972": {
        "haider": "3f9f483bda01a9469f9cfa6fffab57f1afe54af7c6ec3df1c225b79f417461b3",
        "haiderd": "3a2ce05e4009d3c6ac7052e0eb78c1463a264155a69d6a96ca81b650089d1840",
        "haider-tui": "2df052be96f4da49c80cd1160bfe6b8d3b3232c06bf6d19baf5b83628a152a8c",
    },
}


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def read(path: Path) -> dict:
    return json.loads(path.read_text())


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


def own_pid_gone(pid: int, binary: str) -> bool:
    # A recycled PID does not prove an owned daemon is alive. The driver also
    # records its exact wait() exit code and sandbox argv.
    done = subprocess.run(["ps", "-p", str(pid), "-o", "command="],
                          capture_output=True, text=True)
    return done.returncode != 0 or binary not in done.stdout


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    checks: dict[str, object] = {}
    identity = read(args.raw.parent / "build-identity.json")
    base_build = identity["builds"].get("base")
    versions = ["971", "972"]
    if (args.raw / "r1-973-n5/report.json").exists():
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
        r1 = read(args.raw / f"r1-{version}-n5/report.json")
        checks[f"{version}_r1"] = (r1["hashes_unchanged"] and len(r1["runs"]) == 5
                                   and all(all(info["sandbox_argv"][:3] ==
                                               ["/usr/bin/sandbox-exec", "-f", str(POLICY)]
                                               for info in run["sandbox"].values())
                                           for run in r1["runs"]))
        r2 = read(args.raw / f"r2-{version}.json")
        checks[f"{version}_r2"] = (not r2["failures"] and len(r2["samples"]) == 21
                                   and len(r2["warmups"]) == 5 and r2["parameters"]["phase_attribution"] is False)
        r8 = read(args.raw / f"r8-{version}-n5/report.json")
        checks[f"{version}_r8"] = (r8["hashes_unchanged"] and len(r8["runs"]) == 20
                                   and r8["cpu_accounting_self_check"]["synthetic_timebase_check"] == "passed"
                                   and all(row["outcome"] == "PASS" and row["argv"][:3] ==
                                           ["/usr/bin/sandbox-exec", "-f", str(POLICY)]
                                           and len(row["native_closes"]) == row["width"]
                                           and row["turn_cpu_ms"] >= 0
                                           and row["turn_wall_ns"] > 0
                                           and row["daemon_exit_code"] is not None
                                           for row in r8["runs"]))
        warm = read(args.raw / f"warm-{version}-n5/report.json")
        checks[f"{version}_warm"] = (warm["hashes_unchanged"] and len(warm["rows"]) == 5
                                     and all(row["distinct_sessions"] == 60
                                             and len(row["turns"]) == 60
                                             and row["outcome"] == "PASS"
                                             and row["cleanup"] == "exact_profile_stopped"
                                             for row in warm["rows"]))
        conf = read(args.raw / f"conformance-{version}-good/report.json")
        checks[f"{version}_conformance_peak"] = (conf["hashes_unchanged"] and
                                                  len(conf["rounds"]) == 5 and
                                                  all(row["large_reply"]["status"] == "PASS"
                                                      and row["large_reply"]["evidence"]["peak_rss_bytes"] > 0
                                                      for row in conf["rounds"]))
        checks[f"{version}_owned_r8_daemons_gone"] = all(own_pid_gone(row["pid"], row["argv"][3])
                                                        for row in r8["runs"])
        r9 = read(args.raw / f"r9-{version}-n5/report.json")
        audit = read(args.raw / f"r9-{version}-n5/post-driver-pid-audit.json")
        checks[f"{version}_r9"] = (r9["hashes_unchanged"] and len(r9["rows"]) == 5
                                   and all(row["outcome"] == "PASS"
                                           and row["cleanup"] == "exact_profile_stopped"
                                           and len(row["turns"]) == 3
                                           and len({turn["session_id"] for turn in row["turns"]}) == 1
                                           and row["tui"]["alt_screen_seen"]
                                           and row["tui"]["reply_on_screen"]
                                           for row in r9["rows"]))
        checks[f"{version}_owned_r9_tuis_gone"] = (len(audit) == 5 and
                                                      all(not row["present_after_driver"]
                                                          for row in audit))
        for replay_rows in (1000, 50000):
            tui = read(args.raw / f"tui-{version}-{replay_rows}/summary.json")
            checks[f"{version}_r10_{replay_rows}"] = (
                tui["runs"] == 5 and all(
                    sample["tui_replay_rows"] == replay_rows
                    and sample["alt_screen_seen"]
                    and sample["rss_census_sample_cadence_ms"] == 2
                    and Path(sample["rss_census_samples_path"]).exists()
                    and sample["rss_census_peak_rss_bytes"] >= sample["resident_bytes"]
                    for sample in tui["samples"]))
        r11 = read(args.raw / f"r11-{version}-n5/report.json")
        checks[f"{version}_r11"] = (r11["hashes_unchanged"] and len(r11["rows"]) == 5
                                    and all(row["outcome"] == "PASS"
                                            and row["png"]["bytes"] == 49172
                                            and row["image_attachment_on_screen"]
                                            and row["tui"]["alt_screen_seen"]
                                            and row["tui"]["reply_on_screen"]
                                            and [(block["media_type"], block["decoded_bytes"],
                                                  block["decoded_sha256"])
                                                 for request in row["provider_requests"]
                                                 for block in request["image_blocks"]]
                                            == [("image/png", row["png"]["bytes"], row["png"]["sha256"])]
                                            for row in r11["rows"]))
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
