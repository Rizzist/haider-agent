# Background task cleanup

A failed handoff and both process supervisors wait for process group cleanup
after KILL. Accepting a signal, closing output pipes, and observing the leader's
exit do not establish that the group is gone.

The original leader stays unreaped during cleanup on Unix, pinning its PID and
process group against reuse. Linux and Android enumerate procfs until no live
member remains; zombies and reaped members count as gone. Cleanup uses this
scan even when a signal probe reports a missing group. Unreadable or
unparsable entries remain uncertain and are retried, including transient probe
errors. Confirmation has the same one-second bound as the macOS cleanup check.
Expiry reports a cleanup fault, never successful cleanup.
An incomplete or unreadable stat row is resolved as reaped only when its
process directory is positively missing. A still-visible or reused PID stays
uncertain; the observation does not add a read retry or wait. A direct
no-such-process read error also establishes disappearance.
A zombie main thread can still have live workers. Its procfs thread count
must show that no worker remains before the group is confirmed swept. Missing
or malformed thread counts remain uncertain while the process is visible.
Restricted procfs access on Android or Linux can therefore report a cleanup
fault even when the group's members have exited.

macOS retains its existing check for an exited, unreaped leader with no other
members. Windows retains the exact Job Object until its active process count
reaches zero. These checks run in the shared KILL helper used by the foreground
and explicit background supervisors.

After cleanup, a drain deadline also checks whether both output pipe writers
have closed. A Unix pipe hangup can coexist with unread final bytes. The
supervisor retains those bytes and waits for its readers to deliver EOF, even
if scheduling delayed them past the deadline. A still-open writer on either
stream, or uncertain pipe inspection, retains the existing bounded fault.
Finished readers also leave a finite capture backlog that must be drained.

Other Unix targets use their available process group probe. A zombie-only
group may remain visible there until reaping, so confirmation can expire and
report a fault; there is no portable zombie-aware group enumeration in this
implementation. Windows runtime behavior requires native Windows validation;
cross-compilation alone does not exercise Job completion.

Normal desktop completion still releases descendants. Restart orphan recovery
uses its separate signal-only API and cannot pin a Unix leader owned by a
previous daemon. Descendants that create a different process group are outside
this cleanup contract.
