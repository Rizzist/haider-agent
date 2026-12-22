"""Validate Darwin region snapshots and select the in-window daemon peak."""

from __future__ import annotations

from pathlib import Path
import re
import shutil

REQUIRED = {"pid", "capture_wall_ns", "rss_bytes", "footprint_bytes", "user_cpu_ns", "system_cpu_ns"}
COUNTERS = REQUIRED | {"start_ticks", "child_user_cpu_ns", "child_system_cpu_ns", "mach_timebase_numer", "mach_timebase_denom"}
REGION_SNAPSHOT_HEADER = (
    "address\tsize_bytes\tresident_bytes\tprivate_resident_bytes\t"
    "shared_resident_bytes\tdirtied_bytes\tprotection\tmax_protection\t"
    "user_tag\tshare_mode\toffset\tpath"
)


def region_snapshot_metadata(
    path: Path, expected_pid: int
) -> tuple[dict[str, int | str] | None, str | None]:
    """Parse metadata after validating every row of this PID's raw TSV."""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeError) as error:
        return None, f"cannot read output: {error}"
    return parse_region_lines(lines, expected_pid)


def parse_region_lines(
    lines: list[str], expected_pid: int | None
) -> tuple[dict[str, int | str] | None, str | None]:
    if len(lines) < 3:
        return None, "output lacks metadata, header, or a region row"
    metadata_fields = lines[0].split()
    if not metadata_fields or metadata_fields[0] != "#":
        return None, "metadata line does not start with #"
    metadata: dict[str, int | str] = {}
    for field in metadata_fields[1:]:
        key, _, value = field.partition("=")
        if not key or not value:
            return None, "metadata contains a malformed field"
        if key in metadata:
            return None, f"metadata repeats {key}"
        if key in COUNTERS:
            if len(value) > 20 or not value.isascii() or not value.isdecimal():
                return None, f"metadata contains a non-numeric {key}"
            metadata[key] = int(value)
            if metadata[key] >= 1 << 64:
                return None, f"metadata counter {key} out of range"
        else:
            # Units, sources and future extensions retain their exact spelling.
            metadata[key] = value
    if not REQUIRED.issubset(metadata):
        return None, "metadata lacks one or more required counters"
    for key, expected in (("capture_wall_unit", "nanoseconds"),
                          ("capture_wall_source", "clock_gettime(CLOCK_REALTIME)"),
                          ("cpu_unit", "nanoseconds"), ("cpu_source", "proc_pid_rusage(RUSAGE_INFO_V6)")):
        if key in metadata and metadata[key] != expected:
            return None, f"conflicting {key}"
    if expected_pid is not None and metadata["pid"] != expected_pid:
        return None, f"metadata does not name requested pid={expected_pid}"
    if lines[1] != REGION_SNAPSHOT_HEADER:
        return None, "TSV header does not match the region snapshot schema"
    if len(lines) < 4 or lines[-1] != f"# end {len(lines) - 3}":
        return None, "incomplete region capture or wrong row count"
    end = 0
    for index, line in enumerate(lines[2:-1], start=1):
        fields = line.split("\t")
        if len(fields) != 12:
            return None, f"region row {index} does not have 12 TSV fields"
        if not re.fullmatch(r"(?:0[xX])?[0-9a-fA-F]{1,16}", fields[0]) or any(
            len(value) > 20 or not value.isascii() or not value.isdecimal() for value in fields[1:11]
        ):
            return None, f"region row {index} has a non-numeric counter"
        address, size = int(fields[0], 16), int(fields[1])
        if address < end or not size or address + size > 1 << 64:
            return None, f"region row {index} overlaps or has an invalid range"
        if any(int(v) > size for v in fields[2:5]):
            return None, f"region row {index} resident bytes exceed mapping"
        end = address + size
    return metadata, None


def peak_region_summary(run: Path, pid: int, item_ns: int, sampler_max: int) -> dict:
    snapshot = run / "daemon-regions.tsv"
    if not snapshot.exists():
        return {}
    end_ns = item_ns + 30_000_000
    candidates = []
    for path in run.glob("daemon-regions-*.tsv"):
        identity = path.stem.removeprefix("daemon-regions-")
        try:
            trigger_ns, trigger_rss = map(int, identity.rsplit("-", 1))
        except ValueError:
            continue
        if not item_ns <= trigger_ns <= end_ns:
            continue
        metadata, _ = region_snapshot_metadata(path, pid)
        if metadata is not None and item_ns <= metadata["capture_wall_ns"] <= end_ns:
            candidates.append((metadata, path, trigger_ns, trigger_rss))
    if not candidates:
        raise SystemExit(
            "region helper did not preserve a capture inside the item..item+30ms window"
        )
    peak, path, trigger_ns, trigger_rss = max(
        candidates, key=lambda row: (row[0]["rss_bytes"], row[0]["capture_wall_ns"])
    )
    selected = run / "daemon-regions-peak.tsv"
    shutil.copyfile(path, selected)
    return {
        "region_snapshot_file": selected.name,
        "region_snapshot_source_file": path.name,
        "region_snapshot_trigger_wall_ns": trigger_ns,
        "region_snapshot_trigger_rss_bytes": trigger_rss,
        "region_snapshot_capture_wall_ns": peak["capture_wall_ns"],
        "region_snapshot_capture_rss_bytes": peak["rss_bytes"],
        "region_snapshot_capture_minus_sampler_rmax_bytes": peak["rss_bytes"] - sampler_max,
        "region_snapshot_capture_footprint_bytes": peak["footprint_bytes"],
    }
