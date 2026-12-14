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
restores its own catalog producer and original run ceiling; a later ordinary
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
admitted quota route is saved before resume; a later
next-turn choice cannot replace it between resume and the next request. A newer
explicit provider switch still takes priority.

A pending provider command or provider-menu choice keeps the model, catalog,
budget and confirmation from its original admission, even if the provider
default changes or is removed before the retry. The same command ID completes
that choice after a restart. A retired catalog still refuses the choice and
keeps its pending admission; a different selection needs a new command ID.

Quota choices retain the admitted account, provider, model and account catalog
coordinate, together with the original run ceiling. They do not save an effective
budget for later inference. Each outbound request derives its budget from current
facts for the serving account, bounded by the original run ceiling, the account's declared
ceiling and current context room after input. This applies to live resume, cached routes,
compaction and restart recovery, including old records that saved a model clamp
without an original ceiling. Recovery reconstructs that ceiling from the preceding
run admission.

An explicit provider switch admits the replacement account catalog for the active
model. Its durable active-run record keeps the original quota ceiling, including
when the replacement currently has a smaller limit. Dispatch reads that catalog's
current limits; a later catalog refresh can neither restore the previous account
nor raise the run ceiling. Older private switch records without an admitted
catalog refuse and require a new explicit provider or model choice.

The first request records the serving account with the run, including when a
user budget needs no model limits. Replacing the credential under the same
account name during a wait requires a new selection.

If another account publishes a catalog, dispatch uses the selected account's
matching durable catalog. Current refusals take priority over older cached models.
A listed model can omit either or both limits. At reset, Haider uses the same
budget rule as a fresh request on that account, capped by the original run
ceiling. Any known output limit and remaining context still apply. Custom
endpoints, including keyless ones, supply model IDs only. A removed or hidden
model, unusable limit, rejected or unsupported listing, changed account or
endpoint, or pending account change still blocks resume. A maintained name
alone cannot replace a private listing.
If raw limits change before their model summary is published, dispatch honors the
smaller bounds and keeps the summary's membership refusals. Refusals keep the same
explanation after a restart. A growing or unchanged catalog cannot raise the original run ceiling. The separate next-turn choice
remains independent.

A quota choice made without an account pin retains the account that actually
served the run. Changing the default account does not move that quota choice or
lower its budget to another account's limits. Resume checks the captured account's
quota context and current catalog before resolving its adapter, and retries read
the same current facts again. This does not pin the session. A later ordinary
turn uses its own model choice and the current default, with the existing catalog
reselection checks. A credential-free choice can likewise retain its original
source when a stored account becomes the default.
