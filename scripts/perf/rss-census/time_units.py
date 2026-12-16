"""Explicit units for saved process counters; never infer units from a key."""

from __future__ import annotations

import ctypes
import math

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


def time_ms(sample: dict, key: str) -> float | None:
    """Return milliseconds, or None when the saved provenance is incomplete.

    A timebase attached to a nanosecond record documents its producer only.
    It must not be applied again. The current host's timebase is never used.
    """
    if not isinstance(sample, dict):
        return None
    fields = sample.get("time_fields")
    record = fields.get(key) if isinstance(fields, dict) else None
    if not isinstance(record, dict) or not isinstance(record.get("source"), str) or not record["source"].strip():
        return None
    value = sample.get(key)
    if type(value) not in (int, float):
        return None
    unit = record.get("unit")
    if not isinstance(unit, str):
        return None
    try:
        if not math.isfinite(value):
            return None
        if unit == "mach_ticks":
            numer, denom = (record.get(f"mach_timebase_{part}") for part in ("numer", "denom"))
            # The numerator and denominator are unsigned 32-bit integers.
            if any(type(part) is not int or part <= 0 or part > 0xFFFFFFFF for part in (numer, denom)):
                return None
            return value * numer / denom / 1e6
        divisor = {"nanoseconds": 1e6, "microseconds": 1e3, "milliseconds": 1, "seconds": .001}.get(unit)
        return value / divisor if divisor is not None else None
    except OverflowError:
        return None
