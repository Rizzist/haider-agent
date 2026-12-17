#!/usr/bin/env python3
"""Render every checked cell and delta, including its explicit residual."""

from __future__ import annotations

import argparse
from run_seal import load_output
from pathlib import Path

MIB = 1 << 20


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cells", type=Path)
    args = parser.parse_args()
    document = load_output(args.cells)
    for key, reason in document["unavailable"].items():
        print(f"{key} unavailable — {reason}")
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
            parts = ", ".join(f"{component['name']} {component['bytes']/MIB:+.3f}"
                              for component in cell["components"])
            if heading == "Explained deltas":
                print(f"| {cell['id']} | {cell['total_bytes']/MIB:+.3f} | "
                      f"{cell['n_per_endpoint']} | {cell['endpoint_mad_sum_bound_bytes']/MIB:.3f} | "
                      f"{parts} | {cell['residual_bytes']/MIB:+.3f} | {cell['status']} |")
            else:
                print(f"| {cell['id']} | {cell['total_bytes']/MIB:+.3f} | {parts} | "
                      f"{cell['residual_bytes']/MIB:+.3f} | {cell['status']} |")
        print()


if __name__ == "__main__":
    main()
