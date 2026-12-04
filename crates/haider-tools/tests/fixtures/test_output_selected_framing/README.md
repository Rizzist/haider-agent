These derived and synthetic inputs check selected failure reports separately
from ambiguity disclosure. They are not additional real Cargo captures.

- `completed-before-headerless.raw`: the no-count case of
  `headerless_suites_cannot_borrow_a_completed_binary_for_printed_exits`.
- `printed-abort.raw`: the legacy transformation of `extension-early-error.raw`
  used by `legacy_abort_output_keeps_real_owner`.
- `pending-container.raw`: the legacy transformation of
  `extension-early-error-container.raw` used by `legacy_container_value_stays_owned`.
- `returning-footer.raw`: the legacy transformation of `footer-message.raw`
  used by `legacy_footer_corroboration_keeps_owner`.

- `terminal-tally.raw`: the legacy `footer-error.raw` capture truncated at its
  final tally, as used by `legacy_terminal_tally_keeps_known_totals`.

- `headerless-after-completed.raw`: synthetic partial legacy output with a
  completed report followed by a report missing its Cargo banner and count.
  The two repair markers identify separate reports with the same test name.

- `returning-inventory.raw`: the legacy transformation used by
  `legacy_returning_inventory_stays_owned`, including its process-path rewrite.
- `later-binary-reports.raw`: the shared-name, non-nested-first case of
  `returning_footer_detection_keeps_independent_binary_inventories`; the second
  report prints a nested libtest example.

The private parser regression runs each saved input with LF and CRLF endings.
The public view tests continue to check definite and possible failures separately.
