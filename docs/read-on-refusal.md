# Read on refusal

`fs_edit` and an existing-file `fs_write` still require a session read of the
current bytes. Shell and `process_exec` keep their base behavior and never
grant read coverage. The rules below live in one place,
`crates/haider-tools/src/read_coverage.rs`.

## Coverage

A read records the whole-file digest plus the part of the file it presented
(`FileFreshness.shown_prefix_bytes`: absent = complete, otherwise the raw-byte
prefix `[0, n)`). The numbered page reports exactly which raw bytes it showed;
a continuation marker is never counted.

Redaction is not paging. A redacted span counts as presented once its whole
`[REDACTED:...]` marker is on a page, so a complete read of a file with
redactions is complete coverage. That includes a wholly redacted file such as
`.env`, which is shown as one `[REDACTED:sensitive_file]` marker.
If a page ends inside a marker, the continuation starts at that marker.
Requesting only its suffix grants no credit for the span.

A read whose rendering redacts anything records the per-process keyed
freshness digest (never a guessable hash of the original); it is stable
across pages within a daemon process, so paged coverage of a redacted file
still accumulates. The refusal page is the same safe rendering `fs_read`
returns, and `stale_read` refusals carry no digests on any surface.

Reads of the same digest only extend coverage, and only when the new page
starts inside the already presented prefix. Every freshness reduction (the
broker journal and the daemon's durable per-session state) keeps the maximum
for a given digest. After a daemon restart the process key changes. A previous
keyed read then requires a fresh read before another edit can proceed.

## What coverage authorizes

Every mutation first compares the recorded digest with the current bytes under
the existing file lock (`stale_read` otherwise), including on retry.

- **Anchors match visible text only.** In a file with redacted spans, an
  anchor with no visible match, or whose visible match touches a span, is
  refused with the typed error `anchor_in_redacted_content` (fixed text, no
  nearest candidate, file named as the model sees it); a wholly redacted file
  refuses every anchor. An ambiguous visible anchor gets `edit_anchor_count`
  with the visible count. Files without redactions keep the ordinary
  diagnostic with a nearest candidate. Every verdict depends only on what the
  model was shown, never on the redacted bytes, so edits cannot test guesses
  about a secret. `replace_all` replaces visible matches only.
- **Partial coverage** admits one unique, non-`replace_all` anchor that lies
  wholly inside the prefix. A missing or ambiguous anchor still gets the
  ordinary anchor diagnostic. An anchor past the prefix, `replace_all`, or a
  multi-edit call gets `partial_read`. The prefix moves by the edit's length
  change and never grants the hidden tail.
- **Overwrite** needs complete coverage, as before this lane. After a partial
  read it gets `partial_read`.

`partial_read` names the first unread position in `fs_read` coordinates
(`unread_from` line and column, `total_lines`, and a ready `continue_with`
argument). It gives byte counts only for files without redacted spans, so it
never measures redacted content.

## The follow-up read

After an `unread_file`, `stale_read`, or `partial_read` refusal, the daemon runs
the ordinary permissioned `fs_read` of the same path, starting at the first
unread position. The read passes the same per-tool gates as a dispatched
`fs_read` call: lockdown confines reads to its sandbox, a grant ceiling must
admit `fs_read`, and the effect-class policy must allow it outright. It never
prompts; an Ask policy opens no menu. The read is journaled as an `fs_read`
effect.

Permission checking, the read itself, and its before/after coverage comparison
use one resolved target, even if a file or directory alias changes while the
read runs. Pages and continuation hints retain the caller's path spelling.
An unavailable read grants no new coverage.

The page is attached as `error.current_content` (with `read_truncated`) only
when it presents bytes the session had not been shown. The message then tells
the model to retry. Otherwise the refusal carries a typed
`error.content_withheld` reason (`read_not_permitted`, `read_failed`, or
`no_new_content`) and no "retry" invitation, so a refusal cannot loop.
`anchor_in_redacted_content` never carries content.

Refusal messages and continuation hints name the file by the caller's spelling,
while access checks and content redaction use the resolved target. An innocuous
alias can therefore remain usable even when its target is in a directory whose
name reads as a secret (`password=<value>/notes.txt`). The resolved sensitive
path stays masked on model-facing surfaces.

If the caller's spelling is itself sensitive, the message and the attached
page's continuation hint say to use the same path again with the supplied
offset and column. The typed `continue_with` object then omits `path` and keeps
the continuation coordinates. Neither ordinary `fs_read` pages nor refusal
pages offer `[REDACTED:sensitive_path]` as an executable path.

## Audit and seams

These two tools are the only file content mutations that emit `unread_file`,
`stale_read`, or `partial_read`. `fs_path` has separate path and permission
checks and does not consume read coverage. There is no `apply_patch` tool in
this repository. The `edit` and `write` aliases route to `fs_edit` and
`fs_write`.

The malformed-call strike predicate in `haider-core` matches only
`InvalidToolCall`. Output-limit truncation is excluded from durable repair
recovery. Lane `973-output-cap` owns the live and resume truncation policy and
its typed `output_limit_truncation_repeated` response; this predicate is its
integration seam.
