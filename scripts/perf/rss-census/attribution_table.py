#!/usr/bin/env python3
"""Render additive means and differences, preserving printed sums."""

from __future__ import annotations

import argparse
from fractions import Fraction
from pathlib import Path

from reconcile import MIB, endpoints
from run_seal import load_output
from time_units import fixed


def signed(thousandths):
    whole, part = divmod(abs(thousandths), 1000)
    return f"{'-' if thousandths < 0 else '+'}{whole}.{part:03d}"


def figures(cell):
    total = round(Fraction(cell["total_bytes"]) * 1000 / MIB)
    if cell["components"] is None:
        return signed(total), "unavailable — " + cell["reason"], "unavailable"

    # Largest remainders allocate the displayed total in units of 0.001 MiB.
    # An exactly zero residual or component can never acquire a rounding unit.
    values = [p["bytes"] for p in cell["components"]] + [cell["residual_bytes"]]
    scaled = [Fraction(v) * 1000 / MIB for v in values]
    units = [v // 1 for v in scaled]
    order = sorted(range(len(units)), key=lambda i: scaled[i] - units[i], reverse=True)
    for i in order[:total - sum(units)]:
        units[i] += 1
    parts = ", ".join(f"{p['name']} {signed(v)}" for p, v in zip(cell["components"], units))
    return signed(total), parts, signed(units[-1])


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    document = load_output(parser.parse_args().cells)
    for key, reason in document["unavailable"].items():
        print(f"{key} unavailable: {reason}")
    for heading, items in (("Measured cells", document["cells"]),
                           ("Explained deltas", document["deltas"])):
        print(f"### {heading} (mean of n per endpoint)\n")
        print("| ID | Total MiB | n | Endpoint range MiB | Additive components, MiB | Residual MiB | Status |")
        print("|---|---:|---:|---:|---|---:|---|")
        for cell in items:
            points = endpoints(cell)
            counts = " / ".join(str(e["n"]) for e in points)
            ranges = " / ".join(fixed(Fraction(e["range_bytes"], MIB), 3) for e in points)
            total, parts, residual = figures(cell)
            print(f"| {cell['id']} | {total} | {counts} | {ranges} | {parts} | {residual} | {cell['status']} |")
        print()


if __name__ == "__main__":
    main()
