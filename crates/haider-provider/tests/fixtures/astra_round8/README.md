Astra round-1 synthetic inputs, copied byte for byte for round-8 regression.
`corpus.jsonl` has 7,507 rows and 7,485 distinct inputs. Its SHA-256 is
`d4af8c12a44f43394100ba0728e691358dfa5eee8cfb2bd6a4300dddf1411e2c`.

The generators, adjudicator and review matrices are preserved unchanged.
Run generators and analysis from a disposable copy: they write beside themselves.
The corpus contains spacing, numeric, route, request-ID and address matrices;
the separate review JSON files preserve Astra's original observations, rather
than representing current pass expectations.

The adjudicator has three hard-coded widened-route observations. Report them
separately if the actual route spelling is now unchanged; do not alter its code
or treat those unconditional annotations as new runtime failures.

`local_redact_round8_tests` executes the public provider classifiers. Additional
assertions cover the round-8 rulings and synthetic sibling cases. No provider
endpoint is contacted by these tests.
