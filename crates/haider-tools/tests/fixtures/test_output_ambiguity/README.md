These are byte-preserved local Cargo/libtest captures from the independent
Astra r4 review and the Sol r17 investigation. No providers were contacted.
The remaining inherited/sibling captures are referenced in their existing
fixture directories by wave-expectations.json, with SHA-256 provenance.

The three collision pairs are the already-proven r17 captures: one failed
Cargo run printing another run's framing, and two genuine failed runs, emit
identical bytes. Both receive the same failure tiers and unknown totals.
They are fixtures, not a fresh execution of the collision proof.

wave-expectations.json stores the wave's observed failure names and its first
selected report/message heads, imported from r17's retained Astra outputs.
The durable differential test compares these expectations to the candidate;
it does not execute the wave. The F1/F2 flags identify Astra's 38 owner cases
and six repair-detail cases (including CRLF variants).

A failure identity comprises its binary context and test name. The definite
failure list contains identities shared by the selected and open-section
framings. Identities limited to some framings are possible failures. Repeated
identities have an occurrence count; counts of actual Cargo runs are unknown.
