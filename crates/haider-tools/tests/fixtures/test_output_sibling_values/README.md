# Sibling failure reports

108 byte-preserved LF/CRLF real Cargo captures from Astra r7 (54 sequences). `expectations.json` records owner-specific locations and repair messages, and the wave observations at 62cba664. Closed/ordinary/container/same-owner-close controls retain their previous views.

The twelve `report-kinds-*` captures come from six real Cargo runs (closed, unclosed, and later-closing values, each small/large), with LF and derived CRLF bytes. They cover a Result error after a printed sibling header and a should-panic note immediately followed by the next real header. The test requires these messages under their physical failure owners.

The two `repeated-header-later-close*` captures preserve a real two-failure Cargo run and its CRLF copy. The second test prints a closing quote, an earlier-owner panic example, and its own repeated header before its native panic. The regression derives all sixteen delimiter forms and both output-stream headers from these bytes.

The six `repeated-header-{result,should,panic-message}*` captures preserve three additional real Cargo runs and their CRLF copies. The first owner returns a Result error, misses an expected panic, or opens a value in its panic message. The second owner closes that value, prints an earlier-owner panic example, repeats its own header, and panics. Each report must stay with its physical owner, with the ambiguity disclosure in every rendered view.
