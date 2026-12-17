# Darwin RSS census

Run these commands from the repository root on the Mac mini. Use a disposable
home, the harness loopback policy and local fake providers. Set
`HAIDER_DISCOVERY_DISABLED=1`. Build the helper from
`scripts/perf/darwin-region-snapshot.c`. Point `BIN` at the directory containing
the measured binaries and `HELPER` at the executable helper. Use a fresh
directory for each collection.

## Collect and seal

For two concurrent sessions and one repetition, run

```sh
D=scripts/perf/rss-census
python3 -B "$D/collect.py" collect --output raw --contender 973 \
  --binary-dir "$BIN" --helper "$HELPER" --only r8 --width 2 --repeats 1
```

Omit the last three options to run all workloads. Add `--include 971 "$BIN971"`
and `--include 972 "$BIN972"` to measure the pinned releases in the same run.
The full plan needs the installed conformance adapter, CLI, daemon and TUI.
The one-shot harness measures 21 turns. Other workloads default to five
repetitions. An R8-only run needs just the daemon and helper.

The collector writes `run-seal.json` once. The plan lists the intended builds,
arms, workloads, widths, replay sizes and repetitions. Each file has a relative
path, byte count, SHA-256 and a role referring to that plan. A report can hold
several repetitions. The seal records their positions and any missing, repeated
or failed attempts. A cancelled turn fails its repetition. Collection can exit
nonzero and still leave a seal for the independent results. Restart in a new
directory after an interruption. Old reports are never resumed.

## Materialize and report

```sh
python3 -B "$D/materialize.py" --raw raw --output main.json
python3 -B "$D/report_table.py" main.json
python3 -B "$D/attribution_table.py" main.json
python3 -B "$D/reconcile.py" main.json
```

The main table has 33 rows, including uncollected workloads. Attribution shows
which components add to each memory value or difference, and how many bytes
remain unexplained. Reconciliation checks those sums and the allowed components.
For the four feature arms use the instrumented build and a separate directory.

```sh
python3 -B "$D/collect.py" collect --ab --binary-dir "$FEATURE_BIN" --helper "$HELPER" --output arms
python3 -B "$D/ab_materialize.py" --ab-root arms --base-cells main.json --output ab.json
python3 -B "$D/ab_report.py" ab.json
python3 -B "$D/attribution_table.py" ab.json
python3 -B "$D/reconcile.py" ab.json
```

Omit `--base-cells` to skip instrumentation differences. A/B needs at least
five repetitions. Its table covers six warm offsets and four widths per arm.

Only the materializer reads observations. It uses the role in the seal and
hashes the same bytes it decodes. A changed or missing file makes its dependent
measurements unavailable. Unlisted files cannot replace it. A diagnostic copy
of a reading has no effect on a measurement taken from the collector report.
Each output contains its seal hash and has a companion `.sha256` file. Keep
them with the seal in the same relative locations. A failed output or seal
check stops the report. Materialize again from the sealed run.

## Archives and limits

For an old run in the original census directory layout, use

```sh
python3 -B "$D/collect.py" seal --after-the-fact --raw old-raw
python3 -B "$D/materialize.py" --raw old-raw --output old.json
python3 -B "$D/report_table.py" old.json
```

Every report from such a run carries the line
`inputs sealed after collection; identity not verified`. The importer can
only record what remains. It cannot establish the original source or replace
missing process IDs, units, clock endpoints or CPU components. Untagged time
fields remain unavailable. In particular, historical R10 CPU values derived
from the field suffix alone are invalid. Hashes detect accidental changes.
They cannot protect against someone rewriting the files and their seal or
replacing the outputs and checksums together.

CPU and wall times are noisy. Only ordered readings of one process with
matching clock and unit records yield an interval. Counters may stay flat.
Mach ticks use the recorded host ratio. The region helper already reports
nanoseconds. Warm CPU includes reaped children once where captured. Earlier
self-only data is labelled daemon only. A simultaneous peak comes from the
same sample. Separate maxima can only bound it. Sampled peaks can miss short
spikes. A wait4 high-water mark cannot identify the owner within a launch tree.

The two peak selectors and the sampler share the region validator. A capture
must match the daemon PID, contain the six original counters and complete
region rows, and agree with any declared realtime nanosecond clock. Both the
trigger and the capture must fall within 30 ms of message completion.

Run the controls with

```sh
python3 -B -m unittest discover -s scripts/perf/rss-census -v
python3 -B -m unittest discover -s scripts/perf -v
```
