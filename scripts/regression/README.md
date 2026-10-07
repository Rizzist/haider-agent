The delegated-create mixed-writer regression pairs the current Store with the
immutable schema-33 wave base `088e5a24`. Run it with a fresh evidence directory,
the harness build-slot script, and the loopback-only sandbox policy:

```sh
python3 scripts/regression/delegated-create-mixed-writers.py \
  --evidence /path/to/evidence \
  --build-slot /path/to/runtime/build-slot.sh \
  --sandbox /path/to/loopback-only.sb
```

It runs seven actual old-writer cases, including creation-pin clears and the
old-only A→B→A keep-pin control, plus a parent created by the old Store and
cleared by the candidate. An optional `--candidate-target` reuses a private
worktree-local candidate library target. The script records source identities,
commands, exit codes, binary hashes, and immutable replay journals, then deletes
its own source/build/runtime scratch directory. It requires at least 6 GiB free.

The candidate-open stage opens each Store and reads parent/child metadata to
prepare its lazy pre-epoch projections. Preparation must preserve the journal;
receipt replay must then preserve the complete prepared metadata and journal.

On the turn-latency schema-38 candidate, add `--projection-schema-bridge`.
This explicitly removes only migrations 34–38's derived projections from the
runner's disposable fixtures before each old-writer stage, preserving journal,
session metadata and receipt bytes. Candidate reopening reapplies migrations
and rebuilds indexes over the real old writer's events. The bridge is recorded
in evidence and is not downgrade compatibility: a separate real schema-38
profile must still be refused by the schema-33 daemon.
