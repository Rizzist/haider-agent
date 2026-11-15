# Usage window waits

A provider's typed quota/window signal or a subscription Retry-After above the
60 second transient ceiling may park a run. A cached meter can identify a reset
for an existing signal; an exhausted meter alone cannot turn an ordinary 429
into a quota wait. A bare Haider Code quota error with a short Retry-After also
keeps its original failure instead of borrowing a much later meter reset.
Meter snapshots are ignored after five minutes, after their reset, or when
their receipt time is ahead of the local clock. Haider Code snapshots explicitly
marked cached/stale are ignored. Its allowance snapshots are also ignored when credits or automatic
top-up fund overage. Fresh local funding evidence also suppresses typed Haider
Code quota parks and releases live or recovered waits. No meter network lookup
or credit operation runs at this boundary.

While parked, both live actors and restart recovery inspect local account
eligibility using the same model-aware policy as normal account rotation. An
alternate whose window expires, whose authentication becomes healthy, or which
is newly added can wake an unpinned run. Resolution still owns credential and
trust validation, account activation and the Rotation event. The resume cause
is `account_rotated`. Clearing the parked alias through local authentication
repair wakes it with `reset`. An explicitly pinned alias or endpoint keeps its existing
selection contract.

A local quota refresh also wakes the current alias when its requested model
becomes usable before the old reset, even if another model remains limited.
The original rejected window is retained in both live and recovered checks:
an unchanged expiry keeps its normal timer and jitter, and an unknown-reset
cooldown keeps its re-probe cadence.

The wait currently checks local eligibility once per second. This closes the
wake correctness gap using the existing park timer; it does not reduce Android
wakeups. Event-driven waits need a shared notification for session selection,
account management and durable cancellation, plus timers for *all* model-scoped
alternate windows and sleep/wall-clock correction. That cross-cutting change is
left out of this fix; a slow polling timer alone would delay alternate-account
and cancellation progress.

Headless summaries and `run --status` report the provider and model in the
latest main-run provider request ledger, falling back to the initial run spec
when no request has been made. Child requests cannot overwrite that identity.

Quota recovery keeps the public model spelling and its admitted request
coordinate together. Model-specific windows, saved-account preflight and
provider requests use that admitted coordinate. A recovered quota choice also
restores its own catalog producer and active response budget; a later ordinary
choice remains the next turn's intent.

`haider-daemon`'s `limit_wait_accounts` example is a dedicated real-CLI fixture:
it accepts only a numeric loopback HTTP origin and synthetic lw-a/lw-b/lw-c
OAuth descriptors. It mints test bundles in MemoryVault and uses the normal
account actor, credential broker, rotation policy, worker and recovery paths.
It never loads credential or signing material from disk.

A next-turn choice made before a quota wait keeps its next-turn meaning, including
when the wait follows an automatic fallback or a previous wait. Only a choice
admitted for this run's current quota wait, an explicit provider switch, or an
eligible account rotation may change the active run. Admission saves the run,
wait and provider switch that own the choice before catalog refresh or other
validation. A pending choice keeps that ownership across a restart and can
finish with the same command ID, including when the worker generation changes.
Restart uses the saved ownership, selected catalog and served account. The
checked quota route is saved before resume; a later
next-turn choice cannot replace it between resume and the next request. A newer
explicit provider switch still takes priority.

A pending provider command or provider-menu choice keeps the model, catalog,
budget and confirmation from its original admission, even if the provider
default changes or is removed before the retry. The same command ID completes
that choice after a restart. A retired catalog still refuses the choice and
keeps its pending admission; a different selection needs a new command ID.

Quota choices retain the account catalog that validated their model and limits.
If another account publishes a catalog while the run waits, resume budgets from
the selected account's matching durable catalog. Missing facts or a changed
account or endpoint require a refresh and explicit reselection. Current account
refusals take priority over older cached models. The run keeps its original budget
ceiling, and the selected account's declared ceiling still applies.
If that account's listing becomes unsupported, a maintained model name alone
cannot replace its admitted private limits. Refresh its catalog before resuming.
Catalog refresh refusals keep the same explanation after a restart.

Resume checks the selected account catalog again after provider resolution and
before dispatching a saved route. A newer ceiling or context limit lowers the
budget within the original run ceiling. A growing or unchanged catalog keeps
that ceiling; an unavailable catalog or removed model requires a refresh.
