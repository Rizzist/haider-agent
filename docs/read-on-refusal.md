# Reading a file after a refused change

A shell command creates `report.txt`. The next `fs_edit` is refused because the
session has never read the file. If the full file fits on one ordinary
`fs_read` page, the refusal can include the current text. Review it and try
the change again. The refused call never changes the file.

The same applies to `fs_write` on an existing file, the `edit` and `write`
aliases, and `stale_read` after another writer changes the file. The reason
and file name stay the same. The numbered page follows the error on its own
lines, using the ordinary read's redactions. Compact transcripts identify
the attachment in the tool summary.

## When there is no page

The read must be allowed without asking for permission. Lockdown, a missing
read grant, a denied read, a binary or unreadable file, and a file that needs
another page all leave the original refusal alone. Nested `tool_script`
results travel as script values and have no direct provider tool result.
Use an explicit `fs_read` in these cases. Its existing rules still apply,
including when you request just a range of lines.

## When a retry can succeed

A page takes effect only after a successful provider request delivers it
in full, and its age comes from the read that produced it.

Two changes in one response cannot use each other's refusal pages. If the
request carries several pages for one file, only the newest read counts.
Stopping before the request, an unsuccessful open, or dropping or shortening
the page leaves the file unread. A retry or a different provider must receive
the full result to earn credit.

Credit stays in memory for that session, branch and workspace. A later read
or successful change to the file supersedes the page, even while delivery is
pending. Selecting a workspace clears credit, even for the same path. An edit
or write that finds different bytes retires the old page, even if the new
file is too large to attach. An earlier explicit read still counts if those
bytes return and no later read or successful change replaced it.

A child session starts without the parent's pages. Restarting the daemon
loses automatic credit, even though the transcript still contains the page.
Ordinary reads and successful writes retain their existing journal behavior.
