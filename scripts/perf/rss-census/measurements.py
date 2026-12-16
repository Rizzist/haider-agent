"""Load complete census observations. A failed group never contributes a partial sample."""

from __future__ import annotations

from dataclasses import dataclass
import json
import math
import re
from pathlib import Path
import statistics

from time_units import CPU_KEYS, time_ms, time_record

VERSIONS = ("971", "972", "973")
WIDTHS = (1, 2, 4, 8)
SIZES = (1000, 50000)
OFFSETS = {"0": "R4", "4.5": "R5", "5": "R5", "6": "R5", "15": "R6", "60": "R7"}
ARMS = {
    f"cap{cap}-{mode}": {"HAIDER_RSS_CENSUS_PROMPT_CAP": str(cap),
                         "HAIDER_RSS_CENSUS_IDLE_EVICT": str(int(mode == "evict"))}
    for mode in ("retain", "evict") for cap in (16, 8)
}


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


class Unavailable(ValueError):
    pass


def require(condition, reason):
    if not condition:
        raise Unavailable(reason)


def read_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return None


def field(record, *keys):
    parent = f"record for {keys[0]}"
    for key in keys:
        require(isinstance(record, dict), f"invalid {parent}")
        require(key in record, f"missing {key}")
        record = record[key]
        require(record is not None, f"invalid {key}")
        parent = key
    return record


def sequence(record, key):
    rows = field(record, key)
    require(isinstance(rows, list), f"invalid {key}")
    require(rows, f"missing {key}")
    return rows


def valid(value):
    try:
        return type(value) in (float, int) and 0 <= value and math.isfinite(value)
    except OverflowError:
        return False


def number(record, *keys):
    value = field(record, *keys)
    require(valid(value), f"invalid {keys[-1]}")
    return value


def count(value, key):
    require(type(value) is int and value > 0, f"invalid {key}")
    return value


@dataclass
class Group:
    """All repetitions of one measurement or a reason covering the whole group."""

    items: list
    reason: str = ""

    def map(self, read):
        if self.reason:
            return self
        try:
            return Group([read(item) for item in self.items])
        except Unavailable as error:
            return Group(self.items, str(error))

    def format(self, unit, digits=2, divisor=1):
        n = len(self.items)
        reason = self.reason
        if not reason and (not n or not all(map(valid, self.items))):
            reason = "unit unknown"
        if reason:
            return f"unavailable — {reason} (n={n})"
        values = [v / divisor for v in self.items]
        median = statistics.median(values)
        mad = statistics.median(abs(v - median) for v in values)
        if not valid(median) or not valid(mad):
            return f"unavailable — invalid range (n={n})"
        return f"{median:.{digits}f} ± {mad:.{digits}f} {unit} (n={n})"


def check_hash(doc, expected, prefix=""):
    before, after = (doc.get(prefix + "sha256_" + when) for when in ("before", "after"))
    require(isinstance(expected, str) and re.fullmatch("[0-9a-f]{64}", expected) and
            doc.get("hashes_unchanged") is True and before == after == expected,
            "build hash mismatch")


def cohort(doc, key, *, repeats=None, identity=None):
    rows = []
    try:
        require(isinstance(doc, dict), "missing or invalid report, unit unknown")
        rows = sequence(doc, key)
        require(all(isinstance(row, dict) for row in rows), "invalid observation")
        if identity:
            identity(doc)
        if "schema" in doc and key != "samples" and repeats is None:
            repeats = 5  # historical conformance and width files had five repetitions
        if repeats is not None:
            require(len(rows) == count(repeats, "repeats"), "incomplete repetitions")
        index, start = ("round", 0) if key == "rounds" else ("repeat", 1)
        if key == "samples":
            index = "index"
        if ("schema" in doc and key != "samples") or (any(index in r for r in rows)
                and (repeats is not None or all(index in r for r in rows))):
            indices = [r.get(index) for r in rows]
            require(all(type(i) is int for i in indices) and
                    sorted(indices) == list(range(start, start + len(rows))), f"invalid {index} indices")
        require(all(r.get("outcome", "PASS") == "PASS" for r in rows), "failed repetition")
        return Group(rows)
    except Unavailable as error:
        return Group(rows, str(error))


def modern(record):
    return isinstance(record, dict) and any(key in record for key in (
        "time_fields", "mach_timebase_numer", "mach_timebase_denom",
        "cpu_unit", "cpu_source", "capture_wall_unit", "capture_wall_source", *CPU_KEYS[2:]))


def helper_ratio(rows, ratio):
    if ratio and not rows.reason:
        for row in rows.items:
            snapshots = row.get("snapshots")
            if isinstance(snapshots, dict) and any(
                isinstance(snap, dict) and modern(snap.get("rusage_v6")) for snap in snapshots.values()
            ):
                return None
    return ratio


def child_counters(usage):
    fields = usage.get("time_fields")
    return any(k in usage or (isinstance(fields, dict) and k in fields) for k in CPU_KEYS[2:])


def snapshot_cpu_ms(snapshot, legacy_timebase=None):
    usage = snapshot.get("rusage_v6") if isinstance(snapshot, dict) else None
    if not isinstance(usage, dict):
        return None
    keys = CPU_KEYS if child_counters(usage) else CPU_KEYS[:2]
    if not modern(usage) and legacy_timebase:
        usage = dict(usage, time_fields={k: time_record("mach_ticks", "legacy proc_pid_rusage",
                                                       **legacy_timebase) for k in keys})
    values = [time_ms(usage, key) for key in keys]
    return sum(values) if all(map(valid, values)) else None


def elapsed(samples, ratio=None):
    require(isinstance(samples, list) and len(samples) >= 2, "missing clock endpoint")
    start, end = samples[0], samples[-1]
    times = []
    for sample in (start, end):
        value = number(sample, "monotonic_ns")
        if ratio is not None and not modern(sample):
            times.append(value / 1e6)  # historical live TUI used time.monotonic_ns
        else:
            times.append(time_ms(sample, "monotonic_ns"))
    return times[1] - times[0] if all(map(valid, times)) else None


def turns(row, expected, *, indexed=False):
    items = sequence(row, "turns")
    n = len(items)
    if indexed:
        require("distinct_sessions" in row, "missing session count")
    for size in (expected if expected is not None else n, row.get("distinct_sessions", n)):
        require(n == count(size, "session count"), "incomplete burst")
    if expected is not None or "distinct_sessions" in row or any("index" in t or "session_id" in t for t in items if isinstance(t, dict)):
        indices = [field(t, "index") for t in items]
        require(all(type(i) is int for i in indices) and sorted(indices) == list(range(n)),
                "invalid turn indices")
        ids = [field(t, "session_id") for t in items]
        require(all(isinstance(i, str) and i for i in ids) and len(set(ids)) == n,
                "invalid session coverage")
    return items


def timer_side_valid(offset, start, end):
    return start <= end and (end < 5 if offset < 5 else start >= 5)


def warm_snapshot(row, offset):
    snap = field(row, "snapshots", offset)
    usage = field(snap, "rusage_v6")
    require(isinstance(usage, dict), "invalid rusage_v6")
    require(snap.get("timer_side_valid", True) is True, "missed release boundary")
    if "capture_start_s" in snap or "actual_offset_s" in snap:
        end = number(snap, "actual_offset_s")
        start = number(snap, "capture_start_s") if "capture_start_s" in snap else end
        require(timer_side_valid(float(offset), start, end),
                "missed release boundary")
    return snap


class Burst:
    def __init__(self, rows, doc, legacy=None):
        self.rows = rows
        legacy = helper_ratio(rows, legacy)
        self.turns = rows.map(lambda r: turns(r, doc.get("sessions_per_burst"), indexed="schema" in doc))
        self.snapshots = {s: rows.map(lambda r: warm_snapshot(r, s)) for s in OFFSETS}
        self.cpu = {}
        self.wall = {}
        for offset, snaps in self.snapshots.items():
            def read_cpu(snap):
                usage = snap["rusage_v6"]
                for key in CPU_KEYS[:2]:
                    number(usage, key)
                return snapshot_cpu_ms(snap, legacy)

            self.cpu[offset] = snaps.map(read_cpu)
            self.wall[offset] = snaps.map(lambda s: clock(s["rusage_v6"], "capture_wall_ns"))
        self.has_children = {
            s: {child_counters(snap["rusage_v6"]) for snap in g.items} if not g.reason else set()
            for s, g in self.snapshots.items()
        }

    def timing(self, offset):
        end, start = self.has_children[offset], self.has_children["0"]
        cpu = self.cpu[offset]
        if len(end | start) > 1:
            cpu = Group(cpu.items, "inconsistent child CPU coverage")
        if offset == "0":
            clients = self.turns.map(lambda ts: sum(number(t, "client_cpu_ms") for t in ts))
            return (combine(cpu, clients, lambda a, b: a + b),
                    self.rows.map(lambda r: number(r, "burst_duration_s") * 1000))
        return (combine(cpu, self.cpu["0"]), combine(self.wall[offset], self.wall["0"]))


def combine(end, start, operation=lambda a, b: a - b):
    if end.reason or start.reason:
        return end if end.reason else start
    require(len(end.items) == len(start.items), "incomplete repetitions")
    return Group([operation(a, b) if valid(a) and valid(b) else None
                  for a, b in zip(end.items, start.items)])


def clock(record, key):
    number(record, key)
    return time_ms(record, key)


def reply(row):
    case = field(row, "large_reply")
    if isinstance(case, dict) and case.get("status") == "MISSING":
        raise Unavailable("missing large_reply result")
    require(isinstance(case, dict) and case.get("status", "PASS") == "PASS", "invalid large_reply")
    evidence = field(case, "evidence")
    require(isinstance(evidence, dict), "invalid evidence")
    return evidence


def width_groups(doc, repeats, identity, toggles):
    by_width = {w: [] for w in WIDTHS}
    invalid = ""
    try:
        require(isinstance(doc, dict), "missing or invalid report")
        identity(doc)
        for run in sequence(doc, "runs"):
            w = run.get("width") if isinstance(run, dict) else None
            if type(w) is int and w in WIDTHS:
                by_width[w].append(run)
            else:
                invalid = "missing width" if w is None else "invalid width"
    except Unavailable as error:
        return {w: Group([], str(error)) for w in WIDTHS}

    def verify(run):
        if toggles is not None:
            require(run.get("toggle") == toggles, "arm settings mismatch")
        for key in ("turns", "native_closes"):
            if key in run or "schema" in doc:
                require(len(sequence(run, key)) == run["width"], f"invalid width {key}")
        if "samples" in run:
            peak = max(number(s, "rss_bytes") for s in sequence(run, "samples"))
            require(peak == number(run, "peak_rss_bytes"), "inconsistent peak")
        return run

    groups = {}
    largest = max(map(len, by_width.values()))
    for w, runs in by_width.items():
        if invalid and (not runs or len(runs) < largest):
            groups[w] = Group([], invalid)
        else:
            group = {"runs": runs}
            if "schema" in doc:
                group["schema"] = doc["schema"]
            groups[w] = cohort(group, "runs", repeats=repeats).map(verify)
    return groups


def matrix_summary(root):
    doc = read_json(root / "summary.json")
    require(isinstance(doc, dict) and doc.get("hashes_unchanged") is True and
            isinstance(doc.get("arms"), (dict, list)) and len(doc["arms"]) == 4 and
            all(arm in doc["arms"] for arm in ARMS), "invalid A/B matrix")
    return doc


def arm_input(doc, warm, sha, repeats, toggles, reason=""):
    def identity(data):
        require(not reason, reason)
        check_hash(data, sha)
        require(data.get("repeats", repeats) == count(repeats, "repeats"), "incomplete repetitions")
        if warm:
            require(data.get("toggles") == toggles, "arm settings mismatch")
            require(data.get("sessions_per_burst") == 60, "invalid session count")

    if warm:
        return Burst(cohort(doc, "rows", repeats=repeats, identity=identity), doc)
    return width_groups(doc, repeats, identity, toggles)


def arm_groups(root, arm, summary):
    sha = summary.get("feature_build_haiderd_sha256")
    repeats = summary.get("repeats_per_arm")
    settings = summary["arms"].get(arm) if isinstance(summary["arms"], dict) else None
    reason = ""
    if not isinstance(settings, dict) or settings.get("toggles") != ARMS[arm]:
        reason = "arm settings mismatch"
    if summary.get("feature_build_haiderd_sha256_after") != sha:
        reason = "build hash mismatch"
    return tuple(arm_input(read_json(root / arm / name / "report.json"), name == "warm",
                           sha, repeats, ARMS[arm], reason) for name in ("warm", "r8"))


def contender_hashes(root, version, idle):
    if version in EXPECTED:
        return EXPECTED[version]
    manifest = root.parent / "build-identity.json"
    try:
        if manifest.exists():
            binaries = field(read_json(manifest), "builds", "base", "binaries")
            return {k: field(binaries, k, "sha256") for k in ("haider", "haiderd", "haider-tui")}
        hashes = field(idle, "binary_hashes_after")
        if (idle.get("hashes_unchanged") is True and hashes == idle.get("binary_hashes_before")
                and idle.get("contender", version) == version and isinstance(hashes, dict)):
            return hashes
    except Unavailable:
        pass
    return {}


class Census:
    """One load of a contender's raw files for all reports and materializers."""

    def __init__(self, root, version, legacy=False, *, strict=True):
        self.root, self.version = root, version
        sidecar = read_json(root / "helper-timebase-correction.json")
        self.ratio = {k: sidecar.get(k) for k in ("mach_timebase_numer", "mach_timebase_denom")} \
            if isinstance(sidecar, dict) else {}
        correction = self.ratio if legacy else None
        idle = self.read("r1")
        self.hashes = contender_hashes(root, version, idle)
        self.strict = strict or "schema" in idle or "binary_hashes_after" in idle
        self.daemon = self.hashes.get("haiderd")
        self.client = self.hashes.get("haider")
        self.tui = self.hashes.get("haider-tui")

        def idle_identity(doc):
            if self.strict:
                require(doc.get("binary_hashes_before") == self.hashes == doc.get("binary_hashes_after")
                        and doc.get("hashes_unchanged") is True
                        and doc.get("contender", version) == version and self.daemon and self.client and self.tui,
                        "build hash mismatch")

        self.idle = cohort(idle, "runs", repeats=idle.get("repeats"), identity=idle_identity)
        self.legacy = helper_ratio(self.idle, correction)
        small = self.read("r2", ".json")
        params = small.get("parameters")
        self.small = cohort(small, "samples", repeats=params.get("measured") if isinstance(params, dict) else None,
                            identity=self.small_identity)
        conf = self.read("conformance", "-good/report.json")
        self.rounds = cohort(conf, "rounds", repeats=conf.get("expected_rounds"),
                             identity=self.identity(self.client, "original_"))
        self.large = self.rounds.map(reply)
        warm = self.read("warm")
        rows = cohort(warm, "rows", repeats=warm.get("repeats"), identity=self.warm_identity)
        self.warm = Burst(rows, warm, correction)
        r8 = self.read("r8")
        self.widths = width_groups(r8, r8.get("repeats", 5 if "schema" in r8 else None),
                                   self.identity(self.daemon), {} if "schema" in r8 else None)
        self.live = {}
        self.pairs = {}
        for row in ("R9", "R11"):
            self.live[row] = self.live_group(self.read(row.lower()))
            tag = row.lower() + "-" + version + "-paired"
            path = root / (tag + "-v2-n5/report.json")
            if not path.exists():
                path = root / (tag + "-n5/report.json")
            self.pairs[row] = self.live_group(read_json(path))
        self.replays = {}
        self.streams = {}
        for size in SIZES:
            doc = self.read("tui", f"-{size}/summary.json")
            samples = cohort(doc, "samples", repeats=doc.get("runs"), identity=self.replay_identity)
            self.replays[size] = samples.map(lambda s: replay_size(s, size, self.strict or "surface" in doc))
            self.streams[size] = self.replays[size].map(replay_stream)

    def read(self, name, suffix="-n5/report.json"):
        doc = read_json(self.root / f"{name}-{self.version}{suffix}")
        return doc if isinstance(doc, dict) else {}

    def identity(self, expected, prefix=""):
        def check(doc):
            if self.strict or "schema" in doc or "hashes_unchanged" in doc or prefix + "sha256_after" in doc:
                check_hash(doc, expected, prefix)
        return check

    def warm_identity(self, doc):
        self.identity(self.daemon)(doc)
        require(doc.get("toggles", {}) == {}, "arm settings mismatch")
        if "schema" in doc:
            require(doc.get("sessions_per_burst") == 60, "invalid session count")
        if "sessions_per_burst" in doc:
            count(doc["sessions_per_burst"], "session count")

    def small_identity(self, doc):
        if self.strict or "binaries" in doc or "schema" in doc:
            for name in ("haider", "haiderd"):
                require(field(doc, "binaries", name, "sha256") == self.hashes.get(name), "build hash mismatch")
            require(not doc.get("failures"), "failed repetitions")
            if "schema" in doc:
                count(field(doc, "parameters", "measured"), "measured")

    def replay_identity(self, doc):
        if "surface" in doc:
            count(field(doc, "runs"), "runs")
        if "sha256_after" in doc or "sha256_before" in doc:
            check_hash(doc, self.tui)
        if self.strict or "surface" in doc or any("tui_sha256" in s for s in doc["samples"]):
            require(self.tui and all(s.get("tui_sha256") == self.tui for s in doc["samples"]),
                    "replay build hash mismatch")

    def live_group(self, doc):
        def check(data):
            self.identity(self.tui)(data)
            if self.strict or "daemon_sha256_after" in data or "schema" in data:
                check_hash(data, self.daemon, "daemon_")
            if "binary" in data:
                require(isinstance(data["binary"], str), "invalid binary path")
                expected = str(Path(data["binary"]).parent / "haiderd")
                for run in data["rows"]:
                    tui = field(run, "tui")
                    if isinstance(tui, dict) and "daemon_settled" in tui:
                        require(field(tui, "daemon_settled", "binary") == expected, "daemon path mismatch")
        return cohort(doc, "rows", repeats=doc.get("repeats") if isinstance(doc, dict) else None, identity=check)

    def live_timing(self, row):
        pair = self.pairs[row].map(lambda r: field(r, "workload_timing"))
        if not pair.reason and all(isinstance(t, dict) and {"product_cpu_ms", "wall_ms"} <= t.keys()
                                   for t in pair.items):
            return (pair.map(lambda t: number(t, "product_cpu_ms")).format(
                        "ms turn CLIs/reaped children + TUI/daemon through settle"),
                    pair.map(lambda t: number(t, "wall_ms")).format("ms first turn through TUI settle"))

        samples = self.live[row].map(lambda r: sequence(field(r, "tui"), "samples"))
        historical = not samples.reason and not any(modern(s) for run in samples.items for s in run)

        def cpu(samples):
            last = samples[-1]
            key = "cpu_mach_ticks" if isinstance(last, dict) and "cpu_mach_ticks" in last else "cpu_ns"
            if isinstance(last, dict) and historical:
                last = dict(last, time_fields={key: time_record("mach_ticks", "legacy proc_pid_rusage", **self.ratio)})
            return time_ms(last, key)

        if samples.reason and pair.reason and "hash" in pair.reason:
            return pair.format("ms"), pair.format("ms")
        return (samples.map(cpu).format("ms TUI-only through settle"),
                samples.map(lambda s: elapsed(s, self.ratio if historical else None)).format("ms TUI paint+2s settle"))


def replay_size(sample, size, strict):
    require(sample.get("tui_replay_rows", None if strict else size) == size, "wrong replay size")
    return sample


def replay_stream(sample):
    path = field(sample, "rss_census_samples_path")
    require(isinstance(path, str), "invalid stream path")
    data = read_json(Path(path))
    require(isinstance(data, list) and data, "missing replay stream")
    return data
