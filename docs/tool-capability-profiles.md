# Initial tool capability profiles

The daemon can start a session with a smaller schema pack. Set
`HAIDER_TOOL_PROFILE` in the daemon environment before starting it:

| Profile | Initial tools, in catalog order |
| --- | --- |
| `coding` (interactive default) | `list_tools`, `todo_write`, `task_outcome`, `fs_read`, `fs_glob`, `fs_search`, `fs_write`, `fs_edit`, `process_exec`, `spawn_subagent` |
| `headless` (autonomous default) | `list_tools`, `fs_read`, `fs_glob`, `fs_search`, `fs_write`, `fs_edit`, `process_exec`, `spawn_subagent` |
| `inspection` | `list_tools`, `fs_read`, `fs_glob`, `fs_search` |
| `automation` | `list_tools`, `fs_read`, `fs_glob`, `fs_search`, `fs_write`, `fs_edit`, `process_exec` |
| `discovery` | `list_tools` |

Use `automation` for filesystem/process workflows without task tracking or
delegation and `inspection` for browsing a workspace. The authorized catalog
also carries `test_run` (run one test command, get deterministic
pass/fail/ignored counts plus verbatim failing tests); it is not in any
initial pack — the default instruct-pipe byte budget has no headroom — so
promote it with `list_tools(filter="test_run")`. Unknown or unset profile names
use `coding` for interactive sessions and `headless` for autonomous sessions
created by CLI `run` or agent/workflow automation. This uses the durable session
interaction mode, so restart and compaction select the same default. Ordinary
turns submitted with
`run --session` inherit that session's mode. An explicit profile, including
`coding`, overrides the default in either mode.
The selection applies to the daemon's sessions; changing a client's environment
does not reconfigure a resident daemon. Embedded callers can select the typed
`haider_core::ToolCapabilityProfile` through
`DaemonDependencies::with_tool_capability_profile`.

Profiles select presentation, not authorization. Tool names and effect ceilings
are filtered before selecting the initial pack. In particular, inspection does
not prohibit writes: an authorized mutation tool can still be discovered. Use
grants and permission policy to restrict effects. The Android standalone ceiling
and mobile/computer consent gates still apply. Explicit child or lockdown packs
without `list_tools` retain their complete granted schemas so every granted tool
remains reachable.

Coding preserves the interactive TUI exposure, including `task_outcome` immediately
after `todo_write`. Headless, Inspection, Automation and Discovery omit task
tracking and outcome schemas from their initial packs. Each retains `list_tools`:
an authorized task in any of these profiles can call
`list_tools(filter="todo_write,task_outcome")` to describe and enable both in one
call, wait for the committed discovery result, then call either tool. The
headless discovery description includes this exact filter. `task_outcome`
reports a typed failure. A direct call before promotion is
rejected by the advertised-tool ceiling; it is not a typed task failure. A grant
that excludes `task_outcome` continues to deny it after discovery. Restricted
packs without `list_tools` retain `task_outcome` whenever it is granted. Profile
selection therefore changes when the schema is presented, not whether an
authorized task can report failure.

`HAIDER_TOOL_EXPOSURE` continues to add comma-separated tool names to the initial
profile. `HAIDER_TOOL_EXPOSURE=all` bypasses profile filtering and exposes the
full authorized catalog. Neither setting grants a tool or an effect.

`list_tools` without a filter lists authorized names. A name or keyword filter,
or a comma-separated union of them, describes and promotes up to eight matches
after the discovery receipt commits. Each term prefers an exact name over
keyword matches; whitespace and duplicate terms do not change catalog order.
Any tool whose schema is already present in the current provider request can be
called immediately. A name returned by the unfiltered catalog has no schema
until `list_tools(filter="name")` promotes it. This is the deliberate context
saving boundary; discovery never adds permission.
Committed discovery also refreshes the `tool_script` wrapper schemas, wrapper
admission snapshot and automatic compactor's tool pack within that turn. A
discovered `todo_write` can therefore pass wrapper admission on the next
request; `task_outcome` remains excluded from orchestration wrappers. Every
projection uses the currently authorized and exposed names.
Those discoveries survive subsequent requests, turns, compaction, provider
refresh and workspace selection, subject to the current grant; forks retain the
existing new-session consent boundary. Catalog order determines schema order,
regardless of discovery order. The selected pack digest remains part of the
cache boundary. Profiles do not change prompt history or durable results.

Smaller packs save schema tokens on requests before discovery. Later promotions
can reduce that saving and may require additional model requests. Fixed-script
measurements do not predict real-model task success or provider billing.

`scripts/qa-gate/tool_discovery_measure.py` captures an eight-request workflow
against a local fake provider. It compares the explicit coding pack with the
headless default on the same binaries, adds discovery to an existing tool batch,
checks the external file edit and final response, then exercises cold recorded
replay and the discovered failure tool. Its net token comparison includes all
captured request and response bytes with the pinned AHRB reference tokenizer.
