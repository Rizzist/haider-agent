"""Explicit units for saved process counters; never infer units from a key."""

from __future__ import annotations

import ctypes
from decimal import Decimal
from fractions import Fraction

from run_seal import require

CPU_KEYS = ("user_cpu_ns", "system_cpu_ns", "child_user_cpu_ns", "child_system_cpu_ns")


def mach_timebase() -> dict[str, int]:
    class Timebase(ctypes.Structure):
        _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]

    value = Timebase()
    library = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    library.mach_timebase_info.argtypes = [ctypes.POINTER(Timebase)]
    library.mach_timebase_info.restype = ctypes.c_int
    if library.mach_timebase_info(ctypes.byref(value)) != 0 or not value.numer or not value.denom:
        raise RuntimeError("mach_timebase_info failed")
    return {"mach_timebase_numer": value.numer, "mach_timebase_denom": value.denom}


def time_record(unit: str, source: str, **provenance: int) -> dict:
    return {"unit": unit, "source": source, **provenance}


def exact(value):
    """JSON integers stay integers. Decimal inputs become integer ratios."""
    if type(value) is float:
        value = Decimal(str(value))
    if type(value) is Decimal:
        require(value.is_finite() and -30 <= value.as_tuple().exponent <= 20, "invalid range")
        value = Fraction(value)
    require(type(value) in (int, Fraction) and 0 <= value < 1 << 64, "invalid range")
    return value


def fixed(value, digits=2):
    scaled = round(Fraction(value) * 10**digits)
    whole, part = divmod(abs(scaled), 10**digits)
    return f"{'-' if scaled < 0 else ''}{whole}.{part:0{digits}d}"


def median(values):
    ordered = sorted(values)
    i = len(ordered) // 2
    return Fraction(ordered[i] + ordered[~i], 2)


def middle(values):
    mid = median(values)
    return mid, median([abs(v - mid) for v in values])


def time_ms(sample, key):
    try:
        record = sample["time_fields"][key]
        unit, source = record["unit"], record["source"]
        require(isinstance(source, str) and source.strip(), "unknown source")
        prefix = {"capture_wall_ns": "capture_wall", "monotonic_ns": "monotonic"}.get(key, "cpu")
        if prefix == "capture_wall":
            require(unit == "nanoseconds" and "monotonic" not in source.lower(), "conflicting clock")
        if prefix == "monotonic":
            require("realtime" not in source.lower(), "conflicting clock")
        for k in ("unit", "source"):
            require(sample.get(prefix + "_" + k, record[k]) == record[k], "conflicting metadata")
        value = exact(sample[key])
        if unit == "mach_ticks":
            parts = []
            for k in ("mach_timebase_numer", "mach_timebase_denom"):
                v = record[k]
                require(type(v) is int and 0 < v <= 0xffffffff and sample.get(k, v) == v, "bad timebase")
                parts.append(v)
            return Fraction(value * parts[0], parts[1] * 1_000_000)
        scale = {"nanoseconds": 1, "microseconds": 1000, "milliseconds": 10**6, "seconds": 10**9}
        return Fraction(value * scale[unit], 10**6)
    except (TypeError, KeyError, ValueError, ArithmeticError):
        return None


def interval(before, after, clock, counters=()):
    """Subtract only ordered observations from one process and clock domain."""
    require(type(before.get("pid")) is int and type(after.get("pid")) is int and before["pid"] > 0 and
            before["pid"] == after["pid"] and before.get("start_ticks") == after.get("start_ticks"),
            "process mismatch")
    deltas = []
    for key in (clock, *counters):
        for reading in (before, after):
            require(key in reading, f"missing {key}")
        start, end = time_ms(before, key), time_ms(after, key)
        require(start is not None and end is not None and
                before["time_fields"][key] == after["time_fields"][key], "unit unknown")
        require(end > start if key == clock else end >= start, "unordered readings")
        deltas.append(end - start)
    return deltas[0], deltas[1:]


def ratio(value):
    """JSON byte counts are integers or lossless numerator/denominator strings."""
    return value.numerator if value.denominator == 1 else str(value)


def median_mad(values):
    mid, mad = middle(values)
    return dict(median=ratio(mid), mad=ratio(mad), min=min(values), max=max(values))


def reading(pid):
    from turnperf_support import _darwin_rusage
    import time
    usage = _darwin_rusage(pid)
    meta = time_record("mach_ticks", "proc_pid_rusage(RUSAGE_INFO_V4)", **mach_timebase())
    fields = dict.fromkeys(CPU_KEYS, meta)
    fields["monotonic_ns"] = time_record("nanoseconds", "time.monotonic_ns")
    return dict(pid=pid, start_ticks=usage.ri_proc_start_abstime, monotonic_ns=time.monotonic_ns(),
                time_fields=fields, user_cpu_ns=usage.ri_user_time, system_cpu_ns=usage.ri_system_time,
                child_user_cpu_ns=usage.ri_child_user_time, child_system_cpu_ns=usage.ri_child_system_time)
