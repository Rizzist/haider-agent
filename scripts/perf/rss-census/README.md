# Census report time units

Each client CPU counter and sampler timestamp has a `time_fields` record beside
its value. The record contains `unit` and `source`. A `mach_ticks` record also
contains the source host's `mach_timebase_numer` and `mach_timebase_denom`.
For example:

```json
{
  "cpu_total_us": 4800000,
  "time_fields": {
    "cpu_total_us": {
      "unit": "mach_ticks",
      "source": "proc_pid_rusage(RUSAGE_INFO_V4).ri_user_time + ri_system_time",
      "mach_timebase_numer": 125,
      "mach_timebase_denom": 3
    }
  }
}
```

The legacy field names remain compatible with existing readers. Their suffixes
do not establish a unit. R10 converts CPU time using the sample's record:
ticks × numerator ÷ denominator ÷ 1,000,000 gives milliseconds. Nanoseconds and
microseconds use their recorded units directly. The report never substitutes
the reporting machine's timebase or the helper's sidecar for R10 provenance.
Missing or invalid provenance prints `unit unknown`, including historical
samples. An unknown sample makes the whole summary unknown; it is not dropped
from the median.

The region helper already converts CPU time to nanoseconds. Its header now
records that unit, source and timebase; `snapshot.py` preserves those records.
The report does not apply the timebase again, even with
`--legacy-helper-ticks`. That option applies only to old helper output without
records and requires its saved source-host timebase to produce CPU time.
R2, R3 and R8 use their existing millisecond inputs.

R9 and R11 prefer complete paired workload timings. For TUI-only measurements,
the report converts each run's final CPU counter and both clock readings
using their own records before calculating the median and spread. A malformed
record leaves the affected cell unknown. Only historical live TUI samples
without `time_fields` use the saved source-host timebase from
`helper-timebase-correction.json`. Both historical CPU keys stored ticks.
The historical wall clock came from `time.monotonic_ns` and needs no ratio.

The standard and census peak memory commands use the same region validator
as the sampler. Each capture must name the sampled daemon, include the six
original counters and have complete region rows. The trigger and capture
must both fall between the completed message and 30 ms later, inclusive.
The selector ranks eligible captures by measured RSS and then capture time.

Earlier versions of the census report divided R10 raw ticks by 1,000 and called
the result milliseconds. Those CPU columns are invalid: on a 125/3 timebase
they were 24 times too large, and on a 1/1 timebase 1,000 times too large. This
correction changes reporting, not product CPU use. Old raw evidence must stay
unchanged; re-render it as unknown unless its original unit and source-host
timebase are recorded. No measured R10 CPU table is committed in this lane.

Run the report controls with:

```sh
python3 -B -m unittest discover -s scripts/perf/rss-census -v
python3 -B -m unittest discover -s scripts/perf -v
```

They exercise the report CLI in both modes for 971/972/973 and both replay
sizes. The live macOS control compares one native counter interval with
`getrusage` within 1%; reusing it in six fixture cells is not a census campaign.
