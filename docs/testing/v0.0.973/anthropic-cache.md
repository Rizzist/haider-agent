Anthropic cache efficiency (lane 973-anthropic-cache)

The AHRB-shaped capture replays its pinned five fixture contents and eight
primary requests, with 17 native tool calls in batches 5/5/3/1/1/1/1. The fake
emits those calls as real Anthropic SSE blocks, and the adapter must decode all
17 IDs. It uses controlled system/tool definitions and synthetic write receipts;
it does not execute filesystem effects or claim a complete AHRB benchmark run.
Its captures are named ahrb-shape-8-api-key.json and ahrb-shape-8-oauth.json.

The provider measurement sends an eight-turn script and a forty-turn script
through the actual API-key and OAuth HTTP adapters to a recording loopback
provider. Each turn contains a user request, a completed tool round and an
identical retry. A child request inherits the prefix on turn four. The long
script replaces history atomically once, before turn twenty-one, and rebuilds
the adapter to model a reconnect. This adapter fixture supplies typed history;
it does not execute a subagent or the durable compaction service. Those paths
need the separate actor/daemon and in-turn-compaction candidate checks.

The fake reports cache_creation_input_tokens and cache_read_input_tokens from
the exact received prefixes, account and model. It writes only marked prefixes
and reads prior entries within twenty lookup positions of a marker. Reads are
completed before writes, so a cold request cannot hit its own new entries.
Counters use ceil(serialized UTF-8 bytes / 4), including the fake's canonical
prefix envelope. They are deterministic synthetic units, not a Claude tokenizer
or live billing. The fake does not simulate eviction, elapsed TTL, concurrent
first writes, mixed-TTL pricing or model-specific thinking invalidation.

Anthropic allows four markers and checks twenty positions per marker, including
the marked position. Empty text is ineligible as a cache endpoint. Retaining
the prior history endpoint protects reuse beyond the lookback window; removing
it merely to match another client's marker count would need further evidence.
Source: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
(checked 2026-10-12).

Capture reproduction (run every Cargo command through runtime/build-slot.sh,
with a private worktree-local target and at least 6 GiB free):

```sh
CARGO_TARGET_DIR="$PWD/target/anthropic-capture" \
  HAIDER_CACHE_EVIDENCE_DIR=/absolute/private/capture \
  /Users/rizzist/Developer/haiderharness/runtime/build-slot.sh anthropic-capture -- \
  sandbox-exec -f /absolute/path/to/loopback-only.sb \
  cargo test --locked -p haider-provider --lib \
  cache_efficiency_tests
python3 scripts/qa-gate/anthropic_cache_measure.py \
  /absolute/private/capture/ahrb-shape-8-api-key.json \
  /absolute/private/capture/ahrb-shape-8-oauth.json \
  /absolute/private/capture/adapter-8-api-key.json \
  /absolute/private/capture/adapter-8-oauth.json \
  /absolute/private/capture/adapter-40-api-key.json \
  /absolute/private/capture/adapter-40-oauth.json \
  --output /absolute/private/measurement.json
```

The stress tables include every per-turn request, including the unchanged
retry and the inherited child probe. A history bust means the cache read falls
below the preceding request's cached extent, excluding the initial cold write.
An unchanged retry must create zero cache tokens. One atomic history replacement
must cause exactly one history bust. Each normalized SSE counter is compared
with the fake's corresponding received-request counter.

The daemon's existing
prompt_cache_http_actor_journal_usage_report_conserves_two_turn_and_tool_reads
test additionally covers its eight-turn actor/tool loop, SQLite journal and
usage.report conservation. Its controls-off run is a counterfactual and must
not be labeled the historical planner baseline. For a before/after comparison,
run the same measurement instrumentation on the base planner and the candidate.
Record source identities, compilation logs and differing executable hashes;
remove private targets after saving those hashes.

See the lane's private result.md for executed measurements, source and binary
identities, gate logs, and the lane verdict.
