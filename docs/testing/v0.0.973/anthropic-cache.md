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
(checked 2026-11-16).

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

Production-path measurement (haider-daemon `anthropic_cache_runtime_tests`)

The adapter captures above supply typed metadata by hand. The runtime suite
drives the real daemon path instead: session hub, worker, prompt-history
compiler, actor, `fs_read`, the compaction service, a daemon restart and the
real Anthropic HTTP adapter, all against the same loopback recording fake.
Scenarios: the AHRB eight-request task (17 reads in batches 5/5/3/1/1/1/1),
eight short turns, four long tool-loop turns (each longer than the 20-block
lookback), forty turns with one manual compaction after turn 20 and a restart
after turn 30, and a fast-mode session that crosses the structural-trim tier and restarts
after a trim, requiring no extra history rewrite on recovery. A second
fast-mode case seeds 36 old tool pairs, then reads 30 more files in one active
turn; it requires both structural tiers and one rewrite per trim. Its 66
separate fixture paths repeat the same five file sizes.

Structural trims declare a provider-view epoch from the persisted removal
selection and conversation operation number. Repeated selections declare new
epochs, while tool-output savings and restart preserve the current one. Summary
compaction keeps its existing epoch. Retry and new-nudge cache boundaries
follow the trimmed message coordinates. Exact prefix validation stays enabled.

Restored prompt checkpoints retain only a journal suffix. Tree-head lookup
rebuilds the resident ancestry from the revision-checked journal once, so an
omitted parent is not mistaken for corrupt history. Later resident lookups
avoid a complete replay through idle cleanup. Compiled prefixes survive only
when both the journal revision and mutation generation still match the rebuilt
index; a concurrent rewrite cannot restore stale prompt text. A genuinely
absent durable parent remains an error.
The 40-turn cases require every read and exactly 81 requests with the manual
summary, or 80 requests in fast mode. The active-loop case requires all 30 reads.

Each marker keeps its own backward lookup window, ending at that marker.
Later tool blocks cannot extend an earlier marker's read range. Adjacent
same-role messages preserve consecutive tool-call and tool-result grouping;
separate tool rounds remain separate positions.

The fake also reports `ideal` (the longest previously written entry that is a
prefix of the request, ignoring markers and lookback) and per-message unit
offsets. Each request is classified against the one before it:
- reusable prefix: the previous request's history up to its newest marker,
  cut at its request-local snapshot (the daemon's volatile session context,
  spliced before the current user; a later turn never resends it);
- rewrite: the reusable prefix is not resent byte-for-byte (compaction/trim);
- bust: it is resent but read below its cached size (must be zero);
- missed: read below `ideal` (must be zero).

Placement rule (planner): besides system, final tool and the newest boundary,
Anthropic requests mark the previous request's reusable end and, when a
request-local snapshot is spliced in, the last durable boundary before it.
When those three history anchors need every remaining slot, the final-tool
marker yields (the system entry already covers the tool schemas). A request
whose provider-view epoch differs from the previous request's (a new turn's
snapshot) anchors on the newest durable marker the previous request wrote
below its live region, so the next turn reads its durable history exactly
however long the previous turn's tool loop was.

Under the current snapshot placement (CG-M1: the snapshot immediately
precedes the accepted current user), content after the previous turn's
snapshot is re-written once per turn; the runtime JSON reports it as
`snapshot_rewrite`. That is a prompt-layout decision, not a placement defect.

Reproduce (through runtime/build-slot.sh, at least 6 GiB free):

```sh
HAIDER_CACHE_EVIDENCE_DIR=/absolute/private/runtime \
  cargo test --locked -p haider-daemon --lib -- anthropic_cache_runtime_tests
```

The discovery regression uses the daemon's cached immutable headless tool
catalog with the real Anthropic HTTP adapter and the same recording fake.
Four turns perform fifteen native reads and two `list_tools` calls (21 HTTP
requests). The first discovery promotes `todo_write`; repeating it leaves the
tool list unchanged. Twelve tool rounds exceed the twenty-block lookup window
before the following turn. The test requires exactly one tool-list change and
one cache bust for that change, then no loss of unchanged content on repeated
discovery, the next turn's catalog installation or daemon restart. Raw captures
are named `discovery-turn.json` and `discovery-turn-requests.json`.
