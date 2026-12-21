# Token origins in `/usage`

Press **o** in `/usage` to see which requests consumed tokens on this device.
Press **o** again to return to accounts. You can also open
`/usage origins [provider]` with a case-insensitive provider prefix. Use the
up and down arrows or page keys to scroll. Selecting the view uses the
current report. Account selection and identity reveal are inactive here.
Numbered suffixes distinguish names that shorten to the same label.

## Reading the total

The table covers provider-reported work in retained sessions, including
sessions without a configured account. Each row owns whole requests. A
request contributes its logical input (including cache reads and writes),
billed output, and only the reasoning charged in addition to that output.
The rightmost column is their sum. Narrow terminals show just the sum.
When only input and output totals were recorded, the table uses those
totals. Some earlier providers recorded cache reads separately and others
included them in input. If the record cannot establish how cache or
reasoning tokens overlap, a **Partial** line preserves the raw fields.
Unknown components and any total that depends on them show `n/a`. Counts
that exceed the reporting range also show `n/a`. Local estimates are excluded. Hosted tool calls have no separate token counter in the current
journal. Their split shows `n/a` and the enclosing request stays intact.

For a request that could belong to several rows, the first applicable
category wins.

1. **Compaction** covers summary requests, including a child's compaction.
2. **Skill** groups requests after a successful local read of
   `skills/<name>/SKILL.md` in the same run. A later successful skill read
   changes the group. A matching result must include file content.
   The reader records whether the page contains any nonblank file text
   after masking and paging. A literal example counts, even when it
   looks like a placeholder. Text beside a placeholder also counts.
   Directory listings and empty pages leave the current skill unchanged.
   So do pages containing only line numbers, footers, placeholders or
   fragments of placeholders. For older journals without a tool activity,
   a successful local read must confirm the same path. If the read is
   uncertain or the page could contain only replacements, subsequent
   requests go to **Unattributed** until a proven skill read or run end.
   This measures the request context. It cannot tell whether the model
   followed the instructions or how many tokens the file itself cost.
3. **Monitor** identifies one active monitor admission. Multiple active
   admissions at dispatch put the request under **Unattributed**.
   **Workflow** identifies the active root in the session, including a
   delegated workflow. Pinning a dependent todo does not transfer ownership.
4. **Subagent** uses the child's durable identifier, including nested and
   detached work. An available local callsign serves as its display label.
5. **Automation** identifies the autonomous session. **Main thread**
   covers ordinary interactive requests. Missing or unknown request
   scope goes to **Unattributed**.

The daemon reconstructs context at dispatch from existing journal facts.
A later streaming update replaces the earlier snapshot. Forking a session
copies its earlier requests into the new session. **Accounts** counts that
copied work again. **Origins** and local history count it once in the
original session, so their totals can be lower. New requests in the fork
count as usual.

Legacy cumulative records replace earlier snapshots for the same run,
agent, request kind and account, even when a rotation changes the cache epoch. They have no
per-request cache diagnostics. Reading the table leaves the account totals and the history
ledger unchanged.

## Reading the cache diagnostics

Hit percentage is cache-read input divided by logical input, weighted by
tokens. A hit is a request with a positive read. A miss requires a reported
zero and complete input coverage. Missing or inconsistent telemetry yields
`n/a`. Unknown request kinds contribute tokens but supply no cache evidence.
With partial coverage, only the counts for covered requests are shown.

A miss cause is an inference. Expected rebuilds count misses following a
model, configuration, tool or prefix change, planned compaction, or an
elapsed lifetime. A miss inside the lifetime can still have an unknown cause.

Warm and cold compare a recorded gap to the **preceding** lifetime for a
comparable prefix and cache domain. A gap at least as long as that lifetime
is cold. The report prefers an unambiguous provider write lifetime and can
use a previously emitted cache control. A mixed write lifetime, changed
domain or missing gap leaves this comparison unavailable. The same applies
when the recorded gap refers to a different request than the prefix does. These counts
cannot establish that a provider retained or evicted an entry.

The optional `usage.report` field `report.attribution` carries these rows and
cache counts by provider. Older daemons omit it. New file reads can include
the optional boolean `result.visible_file_content` in the tool result.
Older readers ignore it. The field stays out of model prompts. Viewing
Origins makes no extra inference requests.
