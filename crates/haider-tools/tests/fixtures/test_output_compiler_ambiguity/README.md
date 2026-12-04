# Compiler output and ambiguous test ownership

The 28 `astra_r5_review` captures are byte-preserved from Astra r5's real Cargo
runs against candidate 8f0073590d1f2e872b138089093352810803cfc5. Sixteen contain the
reported loss; the others are compiler-bearing or test-only controls.

The `r20_compiler_siblings` captures exercise Cargo-level output before, between,
and after test suites, package/workspace loops, cached/release/custom profiles,
linker/build-script failures, later warnings/totals, and interrupted compilation.
The possible-compiler case prints a compatible closing inventory followed by a
compiler example inside an actual failing test. One framing leaves that block
outside a test; another retains it inside. It must be disclosed as possible and
excluded from definite compiler counts. The owned-compiler control has no
compatible closing before its printed compiler example.

All producers are local, offline Rust/Cargo programs. The `-crlf.raw` files are
byte conversions of their LF counterparts, not native Windows execution.
Producer sources, commands, exits and hashes are recorded in the private lane
receipt at `state/evidence/973-output-reducers/25-sol-r20`.

`wave-compiler-identities.json` records the error codes, primary locations and
failure total lines shown in each of foreground, digest, and public test_run by
wave 62cba66432d6bd08b08e2c2cef1d02d601019fad. It covers all 279 earlier fixtures
plus the 28 Astra r5 captures. Every recorded identity must survive in that same
candidate view, whether definite or explicitly possible. The differential's
negative test proves every view is actually checked.

The `sibling-quoted-abort` LF capture was produced by a real local Cargo test in `quoted-probe/` during r20 self-review. Its CRLF fixture is a byte conversion. The quoted abort line and compiler example stay test output, even when panic report ownership is ambiguous. The probe on 5a66 incorrectly disclosed a possible compiler failure in all three views.
