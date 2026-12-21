"""The collector binds planned roles to bytes. Readers never discover files."""

from __future__ import annotations

import hashlib
import json
import os
from decimal import Decimal

SEAL = "run-seal.json"
SUCCESS_KINDS = ("success", "done")  # CLI wire value and earlier census fixtures
WARNING = "inputs sealed after collection; identity not verified"
MISMATCH = "file does not match its seal"
RUN = "run"
STREAM = "rss-census-samples.json"
SCHEMA = {
    "r1": "rss-census-idle-v1", "r2": "haider.turn-wall.v1",
    "conformance": "rss-census-conformance-v1", "warm": "rss-census-warm-v1",
    "r8": "rss-census-r8-v1", "r9": "rss-census-tui-live-v1",
    "r11": "rss-census-tui-image-v1", "tui": "rss-census-replay-v1",
}
# Field, repetition key, first index and planned count in each producer's output.
LAYOUT = {
    "r1": ("runs", "repeat", 1, "repeats"), "r2": ("samples", "index", 1, "measured"),
    "conformance": ("rounds", "round", 0, "expected_rounds"),
    "r8": ("runs", "repeat", 1, "repeats"), "tui": ("samples", RUN, 1, "runs"),
    **{k: ("rows", "repeat", 1, "repeats") for k in ("warm", "r9", "r11")},
}


class Unavailable(ValueError):
    pass


def require(condition, reason):
    if not condition:
        raise Unavailable(reason)


def unique(pairs):
    result = dict(pairs)
    require(len(pairs) == len(result), "repeated JSON key")
    return result


def decode(data):
    return json.loads(data, object_pairs_hook=unique, parse_float=Decimal,
                      parse_constant=lambda value: require(False, "invalid JSON number"))


def read_json(path):
    try:
        return decode(path.read_bytes())
    except (OSError, ValueError, RecursionError, ArithmeticError):
        return None


def digest(data):
    return hashlib.sha256(data).hexdigest()


def repetitions(doc, scenario, repeats, widths):
    key, index, first, _ = LAYOUT[scenario]
    rows = doc.get(key)
    rows = rows if isinstance(rows, list) else []
    plan = {(w, i): [] for w in widths for i in range(first, first + repeats)}
    for position, row in enumerate(rows):
        if not isinstance(row, dict):
            continue
        w, i = row.get("width"), row.get(index)
        if type(i) is int and (w is None or type(w) is int) and (w, i) in plan:
            plan[w, i].append(position)
    for (width, repeat), positions in plan.items():
        status = "missing"
        if len(positions) > 1:
            status = "repeated"
        elif positions:
            row = rows[positions[0]]
            # A conformance exit describes the suite. Each named case has its own status.
            passed = row.get("outcome", "PASS") == "PASS"
            status = "ok" if passed and (scenario == "conformance" or not row.get("exit_code")) else "failed"
        yield dict(width=width, repetition=repeat, status=status, positions=positions)


class Collection:
    def __init__(self, root, *, historical=False):
        self.root = root.resolve()
        self.plan = []
        self.files = {}
        self.historical = historical

    def file(self, path, role, purpose, repetition=None):
        require(path.resolve().is_relative_to(self.root), "file outside collection")
        name = str(path.relative_to(self.root))
        if path.is_file():
            require(name not in self.files, "duplicate raw file")
            data = path.read_bytes()
            self.files[name] = dict(path=name, size=len(data), sha256=digest(data),
                                    role=role, purpose=purpose, repetition=repetition)
            return data
        return None

    def record(self, path, scenario, arm, builds, repeats, *, size=None, paired=False,
               widths=None, failed=False):
        from measurements import ERRORS, check_source, turns as burst_turns, width_turns, ARMS
        path = path.resolve()
        widths = widths or ((1, 2, 4, 8) if scenario == "r8" else (None,))
        role = len(self.plan)
        entry = dict(scenario=scenario, arm=arm, builds=builds, schema=SCHEMA[scenario],
                     size=size, paired=paired, repeats=repeats, widths=widths, failed=failed)
        self.plan.append(entry)
        raw = self.file(path, role, "report")
        try:
            doc = decode(raw) if raw else {}
            require(isinstance(doc, dict), "invalid report")
        except (ValueError, RecursionError, ArithmeticError):
            doc = {}
            entry["failed"] = True
        count = doc.get("parameters", {}) if scenario == "r2" else doc
        if repeats is None:  # Archive import alone lacks an external plan.
            repeats = count.get(LAYOUT[scenario][3]) if isinstance(count, dict) else None
            entry["repeats"] = repeats if type(repeats) is int and 0 < repeats <= 10000 else 1
        if scenario == "tui" and self.historical and "schema" not in doc:
            doc["schema"] = SCHEMA["tui"]
        try:
            check_source(doc, entry)
        except ERRORS as error:
            entry["error"] = str(error) if isinstance(error, Unavailable) else "invalid collector output"
        if not doc and failed:
            checkpoint = read_json(path.parent / "runs.json")
            doc = {LAYOUT[scenario][0]: checkpoint} if isinstance(checkpoint, list) else {}
        entry["observations"] = list(repetitions(doc, scenario, entry["repeats"], widths))
        for obs in entry["observations"]:
            if obs["status"] != "ok":
                continue
            row = doc[LAYOUT[scenario][0]][obs["positions"][0]]
            try:
                if scenario == "r8":
                    require(row["toggle"] == ARMS.get(arm, {}), "arm settings mismatch")
                    width_turns(row)
                elif scenario == "r2":
                    require(row["terminal_kind"] in SUCCESS_KINDS, "unfinished turn")
                elif scenario in ("r9", "r11"):
                    expected = 3 if scenario == "r9" else 1
                    turns = row["turns"] if scenario == "r9" else [row["turn"]]
                    require(row["session_id"] and len(turns) == expected
                            and len({t["run_id"] for t in turns if t["run_id"]}) == expected
                            and all(t["index"] == i and t["session_id"] == row["session_id"]
                                    and t["exit_code"] == 0 for i, t in enumerate(turns)), "invalid live turns")
                elif scenario == "warm":
                    burst_turns(row, 60)
            except ERRORS:
                obs["status"] = "failed"

        if failed and not raw:
            # Sequential collectors checkpoint completed attempts before starting the next one.
            for obs in entry["observations"]:
                if obs["status"] == "missing":
                    obs["status"] = "failed"
                    break
        if scenario == "tui":
            for i in range(1, entry["repeats"] + 1):
                self.file(path.parent / f"run-{i}" / STREAM, role, "stream", i)
        if scenario != "r2":
            for item in sorted(path.parent.rglob("*")):
                if item.is_file() and str(item.relative_to(self.root)) not in self.files:
                    self.file(item, role, "diagnostic")
        return not entry.get("error") and all(o["status"] == "ok" for o in entry["observations"])

    def finish(self):
        for p in sorted(self.root.rglob("*")):
            if p.is_file() and str(p.relative_to(self.root)) not in self.files:
                self.file(p, None, "diagnostic")
        with (self.root / SEAL).open("x") as out:
            json.dump(dict(schema="rss-run-v1", historical=self.historical, plan=self.plan,
                           files=list(self.files.values())), out, indent=2)
            out.write("\n")


class Run:
    def __init__(self, root):
        self.root = root.resolve()
        self.path = self.root / SEAL
        try:
            raw = self.path.read_bytes()
            seal = decode(raw)
            require(seal["schema"] == "rss-run-v1", "unknown seal")
            self.sha = digest(raw)
            self.historical = seal["historical"]
            self.roles, self.files = {}, {}
            for i, p in enumerate(seal["plan"]):
                key = (p["arm"], p["scenario"], p["size"], p["paired"])
                require(key not in self.roles, "repeated role")
                self.roles[key] = i, p
            for f in seal["files"]:
                if f["purpose"] != "diagnostic":
                    key = f["role"], f["purpose"], f["repetition"]
                    require(key not in self.files, "repeated file role")
                    self.files[key] = f
        except (OSError, ValueError, TypeError, KeyError, RecursionError, ArithmeticError):
            raise SystemExit("missing or invalid run-seal.json (for an archive use seal --after-the-fact)")

    def read(self, role, purpose="report", repetition=None):
        try:
            f = self.files[role, purpose, repetition]
            path = self.root / f["path"]
            require(path.resolve().is_relative_to(self.root), MISMATCH)
            raw = path.read_bytes()
            require(len(raw) == f["size"] and digest(raw) == f["sha256"], MISMATCH)
        except (KeyError, OSError, RuntimeError, TypeError):
            raise Unavailable(MISMATCH)
        return decode(raw)

    def output(self, kind, **data):
        return dict(schema="rss-census-v1", kind=kind, seal=str(self.path), seal_sha256=self.sha,
                    historical=self.historical, plan=[p for _, p in self.roles.values()], **data)


def save_output(path, data):
    data = dict(data, seal=os.path.relpath(data["seal"], path.parent.resolve()))
    raw = (json.dumps(data, indent=2) + "\n").encode()
    path.write_bytes(raw)
    path.with_name(path.name + ".sha256").write_text(digest(raw) + "\n")


def load_output(path, kind=None):
    try:
        raw = path.read_bytes()
        require(digest(raw) == path.with_name(path.name + ".sha256").read_text().strip(), MISMATCH)
        doc = decode(raw)
        require(digest((path.parent / doc["seal"]).read_bytes()) == doc["seal_sha256"], MISMATCH)
        require(kind is None or doc["kind"] == kind, "wrong report type")
        if doc["historical"]:
            print(WARNING)
        return doc
    except (OSError, TypeError, KeyError, ValueError, RecursionError, ArithmeticError):
        raise SystemExit("invalid materialized output or seal hash mismatch — materialize again")


def check_generation(event, generation):
    if event.get("worker_generation") != generation:
        raise RuntimeError("event generation does not match the accepted turn")


def completed_turn(stdout, shape, continuation=False):
    from turnperf_support import validate_jsonl
    for line in stdout.splitlines():
        if line.strip():
            decode(line)
    turn = validate_jsonl(stdout, shape, continuation=continuation)
    # The CLI accepted line can omit generation. Its first envelope then binds the stream.
    generation = turn["accepted"].get("worker_generation", turn["events"][0].get("worker_generation"))
    for event in turn["events"]:
        check_generation(event, generation)
    last = turn["events"][-1]
    if (not turn["session_id"] or not turn["run_id"] or turn["terminal_kind"] not in SUCCESS_KINDS
            or last["payload"].get("state") != "done" or last.get("run_id") != turn["run_id"]
            or turn["accepted"].get("run_id", turn["run_id"]) != turn["run_id"]
            or any(event.get("session_id") != turn["session_id"] for event in turn["events"])):
        raise RuntimeError("terminal run or session does not match the accepted turn")
    return turn
