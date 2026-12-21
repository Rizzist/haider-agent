"""Load complete census observations. A failed group never contributes a partial sample."""

from __future__ import annotations

from dataclasses import dataclass
from fractions import Fraction
import re

from run_seal import LAYOUT, MISMATCH, SCHEMA, Unavailable, read_json, require
from time_units import CPU_KEYS, exact, fixed, interval, middle, time_ms

TOLERANCE_NS = 250_000_000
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


def field(record, *keys):
    parent = f"record for {keys[0]}"
    for key in keys:
        require(isinstance(record, dict), f"invalid {parent}")
        if "unavailable" in record:
            raise Unavailable(record["unavailable"])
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


def number(record, *keys):
    value = field(record, *keys)
    try:
        return exact(value)
    except (ValueError, ArithmeticError):
        raise Unavailable(f"invalid {keys[-1]}")


def total(row, key, components):
    result = sum(components)
    require(number(row, key) == result, f"inconsistent {key}")
    return result


def observed_peak(row, key):
    require(row.get(key), f"unobserved {key}")
    return number(row, key)


def combined(row, key):
    # Independent maxima bound the simultaneous observation, never replace it.
    a, b = (observed_peak(row, k + "_peak_rss_kib") for k in ("client", "daemon"))
    return bounded_peak(a, b, number(row, key))


def bounded_peak(a, b, peak):
    require(max(a, b) <= peak <= a + b, "impossible combined peak")
    return peak


ERRORS = (ValueError, TypeError, KeyError, IndexError, AttributeError, ArithmeticError, RecursionError)


@dataclass
class Group:
    items: list
    reason: str = ""

    def map(self, read):
        if self.reason:
            return self
        try:
            return Group([read(item) for item in self.items])
        except ERRORS as error:
            return Group(self.items, str(error) if isinstance(error, Unavailable) else "invalid observation")

    def format(self, unit, digits=2, divisor=1):
        n = len(self.items)
        if self.reason == MISMATCH:
            return f"unavailable: {MISMATCH}"
        if self.reason or not n or None in self.items:
            return f"unavailable — {self.reason or 'unit unknown'} (n={n})"
        try:
            mid, mad = middle([Fraction(exact(v), divisor) for v in self.items])
            return f"{fixed(mid, digits)} ± {fixed(mad, digits)} {unit} (n={n})"
        except ERRORS:
            return f"unavailable — invalid range (n={n})"


def series(subject, samples, prefix=""):
    """Match every sample and both endpoints to one process incarnation."""
    require(isinstance(samples, list) and samples, "missing samples")
    require(all(isinstance(s, dict) for s in samples), "invalid record")
    pid, start = prefix + "pid", prefix + "start_ticks"
    ticks = subject.get(start, samples[0].get(start))
    readings = subject.get("readings", [])
    require(type(ticks) is int and ticks > 0 and type(subject.get(pid)) is int and subject[pid] > 0
            and all(s.get(pid) == subject[pid] and s.get(start) == ticks for s in samples + readings),
            "process mismatch or missing start time")
    if readings:
        begin, end = readings
        require(all(begin["monotonic_ns"] <= s["monotonic_ns"] <= end["monotonic_ns"] for s in samples),
                "sample outside turn window")
    return samples


def program_samples(subject, samples, start, end, prefixes):
    """Use only the requested images, then check coverage on the surviving polls."""

    def matches(s, prefix):
        program = subject.get(prefix + "program")
        return (isinstance(program, str) and program.startswith("/")
                and s.get(prefix + "program_before") == program
                and s.get(prefix + "program_after") == program)

    polls = [s for s in samples if all(matches(s, p) for p in prefixes)]
    require(polls, "program not verified")
    require(type(start) is int and type(end) is int and 0 <= start < end, "missing sampling window")
    samples = [s for s in polls if start <= s["monotonic_ns"] <= end + TOLERANCE_NS]
    require(samples and samples[0]["monotonic_ns"] <= start + TOLERANCE_NS,
            "missed sampling window start")
    require(samples[-1]["monotonic_ns"] >= end - TOLERANCE_NS
            and samples[-1]["monotonic_ns"] > samples[0]["monotonic_ns"],
            "missed sampling window end")
    return samples


def tui_samples(tui, paired=False):
    painted = tui.get("painted_monotonic_ns")
    end = painted + 2_000_000_000 if type(painted) is int else None
    prefixes = ("", "companion_") if paired else ("",)
    samples = tui.get("samples", [])
    if paired:
        samples = [s for s in samples if not s.get("companion_missing")]
    return program_samples(tui, samples, painted, end, prefixes)


def warm_peak(turn, name):
    """Archived daemon maxima were sampled on the already running daemon."""
    if name == "daemon" and "samples" not in turn:
        return observed_peak(turn, "daemon_peak_rss_kib")
    prefixes = {"client": ("",), "daemon": ("companion_",), "combined": ("", "companion_")}[name]
    # A missing native read is not a zero and cannot supply an endpoint.
    polls = [s for s in turn.get("samples", []) if all(s.get(p + "rss_kib") for p in prefixes)]
    samples = program_samples(turn, polls, turn.get("started_monotonic_ns"), turn.get("ended_monotonic_ns"),
                              prefixes)
    for prefix in prefixes:
        pid = turn["daemon_pid" if prefix else "pid"]
        require(all(s[prefix + "pid"] == pid for s in samples), "warm process mismatch")
    if name == "combined":
        peak = max(number(s, "rss_kib") + number(s, "companion_rss_kib") for s in samples)
        return bounded_peak(warm_peak(turn, "client"), warm_peak(turn, "daemon"), peak)
    if name == "daemon" and "daemon_peak_rss_kib" in turn:
        observed_peak(turn, "daemon_peak_rss_kib")
    return max(number(s, prefixes[0] + "rss_kib") for s in samples)


def checked_run(row):
    data = row.get("tui", row)
    if "unavailable" in data:
        raise Unavailable(data["unavailable"])
    if "turn_cpu_ns" in row:
        require(len(row.get("readings", [])) == 2, "missing turn endpoint")
    # Missing live polls do not invalidate separate snapshots or checkpoint CPU.
    if "samples" in data and ("tui" not in row or data["samples"]):
        samples = series(data, data["samples"])
        if "companion_pid" in data:
            require(data["companion_pid"] == row["daemon_pid"], "companion process mismatch")
            companions = [s for s in samples if not s.get("companion_missing")]
            if companions:
                series(data, companions, "companion_")
    return row


def elapsed(samples, *, primary_only=False):
    require(isinstance(samples, list) and len(samples) >= 2, "missing clock endpoint")
    duration = 0
    for a, b in zip(samples, samples[1:]):
        require(isinstance(a, dict) and isinstance(b, dict), "invalid record")
        counters = ("cpu_mach_ticks",) if primary_only else ("cpu_mach_ticks", "companion_cpu_mach_ticks")
        keys = [k for k in counters if k in a or k in b]
        require(a.get("companion_pid") == b.get("companion_pid"), "process mismatch")
        duration += interval(a, b, "monotonic_ns", keys)[0]
    return duration


def cpu_keys(usage):
    return CPU_KEYS if any(k in usage or k in usage.get("time_fields", {}) for k in CPU_KEYS[2:]) else CPU_KEYS[:2]


def snapshot_cpu_ms(snapshot):
    usage = field(snapshot, "rusage_v6")
    require(isinstance(usage, dict), "invalid rusage_v6")
    keys = cpu_keys(usage)
    for k in keys:
        number(usage, k)
    values = [time_ms(usage, k) for k in keys]
    return None if None in values else sum(values)


def timer_side_valid(offset, start, end):
    return offset <= start <= end <= offset + Fraction(TOLERANCE_NS, 10**9)


def checkpoint(data, offset, origin_ns, start_ns, end_ns):
    """Bracket the OS read, ending when the helper returns, before diagnostics."""
    start = (start_ns - origin_ns) / 1e9
    actual = (data.get("capture_monotonic_ns", end_ns) - origin_ns) / 1e9
    valid = timer_side_valid(offset, start, actual)
    if not valid:
        data = {"unavailable": f"missed {offset}s checkpoint at {actual:.6f}s (250 ms tolerance)"}
    return dict(data, nominal_offset_s=offset, capture_start_s=start, actual_offset_s=actual,
                timer_side_valid=valid)


def timed_snapshot(row, offset):
    snap = field(row, "snapshots", offset)
    usage = field(snap, "rusage_v6")
    require(isinstance(usage, dict), "invalid rusage_v6")
    series(row, [usage])
    require(snap.get("timer_side_valid") is True and timer_side_valid(
        Fraction(offset.rstrip("s")), number(snap, "capture_start_s"), number(snap, "actual_offset_s")),
        "missed checkpoint (250 ms tolerance)")
    return snap


def turns(row, expected):
    items = sequence(row, "turns")
    require(len(items) == expected == row.get("distinct_sessions"), "incomplete burst")
    indices = [field(t, "index") for t in items]
    require(all(type(i) is int for i in indices) and sorted(indices) == list(range(expected)), "invalid turn indices")
    ids = [field(t, "session_id") for t in items]
    require(all(isinstance(i, str) and i for i in ids) and len(set(ids)) == expected, "invalid session coverage")
    require(all(t["daemon_pid"] == row["pid"] for t in items), "burst process mismatch")
    return items


class Burst:
    def __init__(self, rows, doc):
        self.rows = rows
        self.turns = rows.map(lambda r: turns(r, doc["sessions_per_burst"]))
        self.snapshots = {s: rows.map(lambda r: timed_snapshot(r, s)) for s in OFFSETS}
        self.has_children = {}
        for s, g in self.snapshots.items():
            coverage = g.map(lambda snap: cpu_keys(snap["rusage_v6"]) == CPU_KEYS)
            self.has_children[s] = set(coverage.items) if not coverage.reason else set()

    def timing(self, offset):
        if offset == "0":
            wall = self.rows.map(lambda r: Fraction(number(r, "burst_duration_ns"), 10**6)
                                 if "burst_duration_ns" in r else number(r, "burst_duration_s") * 1000)
            def cpu(row):
                own = snapshot_cpu_ms(timed_snapshot(row, "0"))
                require(own is not None and len(self.has_children["0"]) == 1, "unit unknown")
                return own + sum(number(t, "client_cpu_ms") for t in row["turns"])
            return self.rows.map(cpu), wall
        def delta(row):
            a, b = [timed_snapshot(row, k)["rusage_v6"] for k in ("0", offset)]
            require(cpu_keys(a) == cpu_keys(b) and len(self.has_children[offset]) == 1,
                    "inconsistent child CPU coverage")
            return interval(a, b, "capture_wall_ns", cpu_keys(a))
        readings = self.rows.map(delta)
        return readings.map(lambda x: sum(x[1])), readings.map(lambda x: x[0])


def width_turns(run):
    width = run["width"]
    turns = sequence(run, "turns")
    ids = [t["session_id"] for t in turns]
    require(len(set(ids)) == len(ids) == width and all(ids), "invalid width sessions")
    require(sorted(c["closed_session_id"] for c in sequence(run, "native_closes")) == sorted(ids),
            "invalid native closes")
    for i, t in enumerate(turns):
        require(t["command_id"] == f"r8-turn-{i}" and t["done"] is True and t["idle"] is True
                and t["submitted"]["session_id"] == ids[i], "invalid width turn")
    require(len({t["submitted"]["run_id"] for t in turns if t["submitted"]["run_id"]}) == width, "duplicate run")
    return run


def width_wall(run):
    if "readings" in run:
        wall, _ = interval(*run["readings"], "monotonic_ns", CPU_KEYS)
        require(number(run, "turn_wall_ns") == wall * 10**6, "inconsistent turn wall")
        return wall
    return Fraction(number(run, "turn_wall_ns"), 10**6)


def width_cpu(run):
    if "readings" in run:
        _, components = interval(*run["readings"], "monotonic_ns", CPU_KEYS)
        parts = [round(sum(pair) * 10**6) for pair in (components[:2], components[2:])]
        require(parts == [run["turn_self_cpu_ns"], run["turn_reaped_children_cpu_ns"]], "inconsistent CPU")
        return Fraction(total(run, "turn_cpu_ns", parts), 10**6)
    return total(run, "turn_cpu_ms", [number(run, k) for k in ("turn_self_cpu_ms", "turn_reaped_children_cpu_ms")])


def checked_peak(run):
    return total(run, "peak_rss_bytes", [max(number(s, "rss_bytes") for s in sequence(run, "samples"))])


def live_wall(timing):
    if "wall_ns" in timing:
        return Fraction(number(timing, "wall_ns"), 10**6)
    return number(timing, "wall_ms")


def live_cpu(run):
    timing = run["workload_timing"]
    turns = run["turns"] if "turns" in run else [run["turn"]]
    if "product_cpu_ns" in timing:
        cli = total(timing, "cli_turn_tree_cpu_ns", [round(number(t, "client_tree_cpu_ms") * 10**6) for t in turns])
        parts = [cli, number(timing, "tui_tree_cpu_ns"), number(timing, "daemon_lifetime_tree_cpu_ns")]
        return Fraction(total(timing, "product_cpu_ns", parts), 10**6)
    cli = total(timing, "cli_turn_tree_cpu_ms", [number(t, "client_tree_cpu_ms") for t in turns])
    return total(timing, "product_cpu_ms", [cli, number(timing, "tui_tree_cpu_ms"),
                                           number(timing, "daemon_lifetime_tree_cpu_ms")])


def replay_cpu(sample):
    if "user_time_us" in sample or "system_time_us" in sample:
        keys = ("user_time_us", "system_time_us")
        total(sample, "cpu_total_us", [number(sample, k) for k in keys])
        require(time_ms(sample, "cpu_total_us") == sum(time_ms(sample, k) for k in keys),
                "inconsistent CPU units")
    return time_ms(sample, "cpu_total_us")


def check_source(doc, plan):
    scenario, builds, arm = plan["scenario"], plan["builds"], plan["arm"]
    require(not plan["failed"] or scenario in ("r8", "conformance"),
            doc.get("unavailable", "failed collection") if scenario == "tui" else "failed collection")
    require(isinstance(doc, dict) and doc.get("schema") == plan["schema"] == SCHEMA[scenario],
            "invalid collector schema")
    require(builds and all(isinstance(v, str) and re.fullmatch("[0-9a-f]{64}", v)
                           for v in builds.values()), "build hash mismatch")
    params = doc["parameters"] if scenario == "r2" else doc
    require(params[LAYOUT[scenario][3]] == plan["repeats"], "incomplete repetitions")
    if scenario == "r2":
        require(not doc["failures"] and doc["mode"] == "one-shot" and all(
            doc["binaries"][k]["sha256"] == builds[k] for k in ("haider", "haiderd")), "invalid one-shot")
        return
    if scenario == "tui":
        require(all(r["tui_sha256"] == builds["haider-tui"] and r["tui_replay_rows"] == plan["size"]
                    for r in doc["samples"]), "replay build or size mismatch")
        return
    require(doc["hashes_unchanged"] is True, "build hash mismatch")
    for when in ("before", "after"):
        if scenario == "r1":
            require(doc["contender"] == arm and doc["binary_hashes_" + when] == builds, "build hash mismatch")
        elif scenario == "conformance":
            require(doc["original_sha256_" + when] == builds["haider"], "build hash mismatch")
        elif scenario in ("r9", "r11"):
            require(doc["sha256_" + when] == builds["haider-tui"] and
                    doc["daemon_sha256_" + when] == builds["haiderd"], "build hash mismatch")
        else:
            require(doc["sha256_" + when] == builds["haiderd"], "build hash mismatch")
    if scenario == "warm":
        require(doc["toggles"] == ARMS.get(arm, {}) and doc["sessions_per_burst"] == 60,
                "arm settings mismatch")


def case(row, name):
    from conformance_rounds import LARGE
    item = field(row, "large_reply") if name == LARGE else field(row, "no_tool", name)
    require(item.get("status") == "PASS" and item["name"] == name, "missing or failed case")
    evidence = field(item, "evidence")
    require(isinstance(evidence, dict), "invalid evidence")
    return evidence


class Census:
    def __init__(self, run, arm):
        from conformance_rounds import LARGE
        self.version = arm
        hashes = [p["builds"] for _, p in run.roles.values() if p["arm"] == arm]
        self.hashes = hashes[0] if hashes else {}
        self.daemon, self.client, self.tui = (self.hashes.get(k) for k in ("haiderd", "haider", "haider-tui"))
        cache = {}

        def group(scenario, width=None, size=None, paired=False):
            entry = run.roles.get((arm, scenario, size, paired))
            if not entry:
                return Group([], "not collected")
            role, plan = entry
            try:
                if role not in cache:
                    data = run.read(role)
                    require(plan["builds"] == self.hashes, "build hash mismatch")
                    require("error" not in plan, plan.get("error"))
                    cache[role] = data
                doc = cache[role]
                key, index, _, _ = LAYOUT[scenario]
                selected = [o for o in plan["observations"] if o["width"] == width]
                require(len(selected) == plan["repeats"], "missing repetitions")
                rows = []
                for o in selected:
                    require(o["status"] == "ok", o["status"] + " repetition")
                    r = doc[key][o["positions"][0]]
                    require(r[index] == o["repetition"], "wrong repetition")
                    rows.append(r)
                return Group(rows)
            except ERRORS as error:
                return Group([], str(error) if isinstance(error, Unavailable) else "invalid observation")

        self.warm = Burst(group("warm"), {"sessions_per_burst": 60})
        self.widths = {w: group("r8", w).map(checked_run) for w in WIDTHS}
        self.idle = group("r1")
        self.idle_streams = self.idle.map(lambda r: series(r, sequence(r, "samples")))
        self.small = group("r2")
        self.rounds = group("conformance")
        self.large = self.rounds.map(lambda r: case(r, LARGE))
        self.live, self.pairs = {}, {}
        for row in ("R9", "R11"):
            self.live[row] = group(row.lower()).map(checked_run)
            self.pairs[row] = group(row.lower(), paired=True).map(checked_run)
        self.replays, self.streams = {}, {}
        for size in SIZES:
            def stream(sample):
                role, plan = run.roles[arm, "tui", size, False]
                samples = run.read(role, "stream", sample[LAYOUT["tui"][1]])
                return series(sample, samples)
            self.replays[size] = group("tui", size=size).map(checked_run)
            self.streams[size] = self.replays[size].map(stream)

    def live_timing(self, row):
        pair = self.pairs[row]
        if pair.reason != "not collected":
            return (pair.map(live_cpu).format("ms turn CLIs/reaped children + TUI/daemon through settle"),
                    pair.map(lambda r: live_wall(r["workload_timing"])).format("ms first turn through TUI settle"))
        samples = self.live[row].map(lambda r: tui_samples(field(r, "tui")))
        return (samples.map(lambda s: time_ms(s[-1], "cpu_mach_ticks")).format("ms TUI-only through settle"),
                samples.map(lambda s: elapsed(s, primary_only=True)).format("ms TUI paint+2s settle"))
