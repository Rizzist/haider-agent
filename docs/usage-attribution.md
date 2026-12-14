# Token origins in `/usage`

Press **o** in `/usage` to see which requests consumed tokens on this device.
Press **o** again to return to accounts. You can also open
`/usage origins [provider]` with a case-insensitive provider prefix. Use the
arrow or page keys to scroll. Selecting the view uses the current report.

## Reading the total

The table covers provider-reported work in retained sessions, including
sessions without a configured account. Each row owns whole requests. A
request contributes its logical input (including cache reads and writes),
billed output, and only the reasoning charged in addition to that output.
The rightmost column is their sum. Narrow terminals show just the sum.
Provider totals without a normalized breakdown use the reported input
and output. The report excludes local estimates and identifies gaps in
coverage. Hosted tool calls have no separate token counter in the current
journal. Their split shows `n/a` and the enclosing request stays intact.

For a request that could belong to several rows, the first applicable
category wins.

1. **Compaction** covers summary requests, including a child's compaction.
2. **Skill** groups requests after a successful local read of
   `skills/<name>/SKILL.md` in the same run. A later successful skill read
   changes the group. This measures the request context. It cannot tell
   whether the model followed the instructions or how many tokens the
   file itself cost.
3. **Monitor** identifies a run admitted for a monitor report.
   **Workflow** identifies a pinned graph, including a delegated workflow.
4. **Subagent** uses the child's durable identifier, including nested and
   detached work. An available local callsign serves as its display label.
5. **Automation** identifies the autonomous session. **Main thread**
   covers ordinary interactive requests. Missing or unknown request
   scope goes to **Unattributed**.

The daemon reconstructs context at dispatch from existing journal facts.
A later streaming update replaces the earlier snapshot. A fork's copied
prefix contributes only in its original session. Legacy cumulative records
use their account subtotals when present. They have no per-request cache
diagnostics. Reading the table leaves the account totals and the history
ledger unchanged.

## Reading the cache diagnostics

Hit percentage is cache-read input divided by logical input, weighted by
tokens. A hit is a request with a positive read. A miss requires a reported
zero and complete input coverage. Missing or inconsistent telemetry yields
`n/a`. With partial coverage, only the counts for covered requests are shown.

A miss cause is an inference. Expected rebuilds count misses following a
model, configuration, tool or prefix change, planned compaction, or an
elapsed lifetime. A miss inside the lifetime can still have an unknown cause.

Warm and cold compare a recorded gap to the **preceding** lifetime for a
comparable prefix and cache domain. A gap at least as long as that lifetime
is cold. The report prefers an unambiguous provider write lifetime and can
use a previously emitted cache control. A mixed write lifetime, changed
domain or missing gap leaves this comparison unavailable. These counts
cannot establish that a provider retained or evicted an entry.

The optional `usage.report` field `report.attribution` carries these rows and
cache counts by provider. Older daemons omit it. No journal format changes
or extra inference requests are required.
