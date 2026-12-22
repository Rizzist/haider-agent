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

Before starting any workload the collector checks the program hashes for
every pinned release. For A/B it checks that the daemon contains both
feature setting names. This catches an ordinary default build in the wrong
directory. The recorded settings are launch requests. The daemon does not
acknowledge its effective configuration.

The collector writes `run-seal.json` once. The plan lists the intended builds,
arms, workloads, widths, replay sizes and repetitions. Each file has a relative
path, byte count, SHA-256 and a role referring to that plan. A report can hold
several repetitions. The seal records their positions and any missing, repeated
or failed attempts. A cancelled turn fails its repetition. Collection can exit
nonzero and still leave a seal for the independent results. Restart in a new
directory after an interruption. Old reports are never resumed.

### Checkpoint timing

Idle offsets start at launch. Warm offsets start when the last command
returns. Text and image runs settle for two seconds after paint. Replay
sampling starts with the first complete frame, after the launcher has
handed off to the TUI. Sampling stops before the settled reads and vmmap.

Each timed capture records its nominal offset, start and actual completion
in seconds on the collector’s monotonic clock. For region captures completion
means the helper returned, before optional diagnostics. The helper also
records the wall time of its process read. A capture must start at or after
the target and finish within 250 ms of it. The final paired sample may be up
to 250 ms before or after the target. A missed checkpoint carries a reason
and contributes no value to that group. The raw diagnostic files remain.

R4 samples each warm command from invocation through return. R9 and R11
measure the live TUI from the painted frame through the two-second settle.
The raw trace retains launcher polls. Each process read records the executable
path from `proc_pidpath` immediately before and after the counters. Both must
match the resolved path of the intended binary. The attached daemon and
combined TUI figures require both programs in the same poll. The warm daemon
can be measured independently of its client.

Filtering precedes peak selection, footprint attribution, addition and
sample timing. Each series needs distinct readings within 250 ms of both
ends. A missed window invalidates the dependent group, including a warm
burst with a missing turn. Independently timed snapshots and workload
counters remain separate. R2 and R3 keep their launch-tree scopes.

Census commands use native process reads only, so a fallback ps cannot add
CPU to the measured child. A missing process peak also prevents a combined
peak. A failed, missing or repeated conformance case affects only that case
across rounds. The suite can still exit unsuccessfully.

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

The main and A/B tables show the median and median absolute deviation (MAD)
of each group. Attribution uses the arithmetic mean of the same repetitions
for totals and parts so they add up, which can give a different total when
the distribution is skewed.

Each endpoint shows its count and range (maximum minus minimum) in order,
with the baseline widths first for a difference of slopes. Missing or
negative parts leave the measured total available and prevent dependent
breakdowns. Every repetition must reconcile on its own. Byte values in
materialized JSON are integers or exact fractions written as strings.
At display time the largest fractional remainders receive the last 0.001 MiB
units so the printed parts and residual sum to the rounded total.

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

Old archives without executable readings show `program not verified` for
the warm client and live TUI series and provide no dependent peaks. The
older warm daemon measurement starts on an already running daemon.

The seal itself is trusted. It protects the raw files, but an edit or
damage to the seal before materialization can reassign valid observations.
The collector also trusts each producer’s clock description. A source
that consistently gives a clock name and a contradictory unit can yield
a wrong interval even when both endpoint records match.

CPU and wall times are noisy. Only ordered readings of one process with
matching clock and unit records yield an interval. Counters may stay flat.
Mach ticks use the recorded host ratio. The region helper already reports
nanoseconds. Warm CPU includes reaped children once where captured. Earlier
self-only data is labelled daemon only. A simultaneous peak comes from the
same sample. Separate maxima can only bound it. Sampled peaks can miss short
spikes. A wait4 high-water mark cannot identify the owner within a launch tree.

The two peak selectors and the sampler share the region validator. A capture
must match the daemon PID, contain the six original counters and complete
non-overlapping rows with positive lengths, and end with the writer’s row
count. Resident counters must fit each mapping. Rebuild the helper before
collecting. Older TSV files without a trailer cannot establish completeness.
Both the trigger and the capture must fall within 30 ms of message completion.
The M1 readers retain the inherited trigger ordering rule (P3). They do not
prove that the filename trigger occurred in the sample stream or that it
preceded the capture. They also rely on the supplied event order. Checking
launcher hand-offs in those inherited M1 readers is deferred to 0.0.974.

After this repair, a further incorrect number blocks this lane only when
it occurs in a real run on a busy machine without controlled scheduling,
withheld readings or artificial programs.

Run the controls with

```sh
python3 -B -m unittest discover -s scripts/perf/rss-census -v
python3 -B -m unittest discover -s scripts/perf -v
```

## Optional daemon retention trace

Build with `rss-census` and set `HAIDER_DAEMON_RETENTION_TRACE=1` before
starting the daemon. The daemon reads the two independent experiment settings
at startup. Only `HAIDER_RSS_CENSUS_PROMPT_CAP=8` reduces the session limit
from 16. Only `HAIDER_RSS_CENSUS_IDLE_EVICT=1` replaces delayed compaction
with body eviction. The ordinary build keeps the original trace and policy.

Each `haider_retention` record identifies the triggering session, phase and
head sequence. Totals and rows for a cache come from one acquisition. Other
caches can change between acquisitions. Session IDs are opaque and appear
verbatim. Setup entries count selectors, so one session can have several.
Attachment counts distinguish that session from all owners.

In the feature build, `envelope_policy_charge_bytes` and
`projection_policy_charge_bytes` are the cache's logical **policy charge**.
Their saturating sum is `body_policy_charge_bytes`. These figures can count
shared text repeatedly, even within one category. The unchanged projection
policy also charges an inline JSON scalar in an array both as a slot and as a
value. Keep all three out of resident byte totals. Active and completed arena
counts describe the two handoff maps. Both can be empty while text remains
reachable. `retained_reply_text_bytes` is therefore null.

The index estimate covers slots in exact projections, append prefixes,
render timelines, tree IDs, tree runs and lineage scopes. The spine estimate
covers ordered tree slots. Tool pack estimates cover the turn cache only.
The following storage is outside these estimates.

- Checkpoint ID vectors, sibling maps, epoch and boundary maps, reply map
  capacity and nested index allocations.
- Registry packs outside the turn cache, key buffers, web-name and variant
  Arc headers, the variant map object, prepared presentations and nested
  catalog and definition data.
- Entries currently held by a reducer or builder, including unfinished
  observe prefixes and pending rows. Observe bytes cover ready entries only.

Unknown counters are null and reports show them as unavailable. SQLite's
counter and the default malloc zone are sampled only on macOS. Tokio worker
count refers to the current runtime when available. It excludes blocking
threads and independent runtimes. None of these diagnostics enters RSS sums.
