# Sibling failure reports

108 byte-preserved LF/CRLF real Cargo captures from Astra r7 (54 sequences). `expectations.json` records owner-specific locations and repair messages, and the wave observations at 62cba664. Closed/ordinary/container/same-owner-close controls retain their previous views.

The twelve `report-kinds-*` captures come from six real Cargo runs (closed, unclosed, and later-closing values, each small/large), with LF and derived CRLF bytes. They cover a Result error after a printed sibling header and a should-panic note immediately followed by the next real header. The test requires these messages under their physical failure owners.

The two `repeated-header-later-close*` captures preserve a real two-failure Cargo run and its CRLF copy. The second test prints a closing quote, an earlier-owner panic example, and its own repeated header before its native panic. The regression derives all sixteen delimiter forms and both output-stream headers from these bytes.
