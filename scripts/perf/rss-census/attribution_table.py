#!/usr/bin/env python3
"""Render every checked cell and delta, including its explicit residual."""

from __future__ import annotations

import argparse
from fractions import Fraction
from pathlib import Path

from run_seal import load_output
from time_units import fixed

MIB = 1 << 20


def mib(value, signed=True):
    sign = "-" if value < 0 else "+" if signed else ""
    return sign + fixed(Fraction(abs(value), MIB), 3)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    args = parser.parse_args()
    document = load_output(args.cells)
    for key, reason in document["unavailable"].items():
        print(f"{key} unavailable: {reason}")
    for heading, items in (("Measured cells", document["cells"]),
                           ("Explained deltas", document["deltas"])):
        print(f"### {heading}\n")
        if heading == "Explained deltas":
            print("| ID | Total MiB | n/endpoint | MAD sum bound MiB | Additive components, MiB | Residual MiB | Status |")
            print("|---|---:|---:|---:|---|---:|---|")
        else:
            print("| ID | Total MiB | Additive components, MiB | Residual MiB | Status |")
            print("|---|---:|---|---:|---|")
        for cell in items:
            parts = ", ".join(f"{component['name']} {mib(component['bytes'])}"
                              for component in cell["components"])
            if heading == "Explained deltas":
                print(f"| {cell['id']} | {mib(cell['total_bytes'])} | "
                      f"{cell['n_per_endpoint']} | {mib(cell['endpoint_mad_sum_bound_bytes'], signed=False)} | "
                      f"{parts} | {mib(cell['residual_bytes'])} | {cell['status']} |")
            else:
                print(f"| {cell['id']} | {mib(cell['total_bytes'])} | {parts} | "
                      f"{mib(cell['residual_bytes'])} | {cell['status']} |")
        print()


if __name__ == "__main__":
    main()
