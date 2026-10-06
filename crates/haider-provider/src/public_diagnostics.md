These finite registries distinguish immutable public diagnostic metadata from
caller identifiers. Lookups are case-sensitive and exact. Unknown suffixes,
paths and values still pass through privacy rules. They do not restore arbitrary
entropy-masked diagnostic tokens.

- `public_diagnostic_models.txt`: sorted union of Anthropic Python SDK Model
  literals at [main](https://raw.githubusercontent.com/anthropics/anthropic-sdk-python/main/src/anthropic/types/model_param.py)
  (SHA-256 `68e948c0d4606d5a94a97f09f267bf20121e9d091991f710ca778ab16f3b4a70`)
  and [v0.67.0](https://raw.githubusercontent.com/anthropics/anthropic-sdk-python/v0.67.0/src/anthropic/types/model_param.py)
  (SHA-256 `6bd163bb82eb597b41555c3f68db410bbe53e17e50ac27dfafbef4d4c2bfa7f0`).
  Exact model atoms are shielded after explicit labelled-secret scanning, so
  caller-chosen suffixes or credential assignments do not gain an exemption.
- `node_internal_modules.txt`: 287 sorted `internal/` keys from Node v22.23.2
  `Object.keys(process.binding("natives"))`. Only the module path is shielded;
  line/column numbers still receive the prose digit check. Node describes its
  [compiled built-in modules](https://nodejs.org/api/modules.html#built-in-modules).
- `jdk_modules.txt`: sorted names from `java --list-modules` on JDK 17.0.20.1,
  without the `@version`. Used only to disambiguate complete Java
  `at module/method(File.java:line)` syntax from a schemeless URL. The actual
  frame remains visible to all secret, digit and entropy rules.
- Google RPC type routes enumerate the public message types in
  [error_details.proto](https://raw.githubusercontent.com/googleapis/googleapis/master/google/rpc/error_details.proto),
  under exactly `type.googleapis.com/google.rpc.*`. Variable extensions and
  query values are not exempt.
- The exact `generativelanguage.googleapis.com/*` counters reuse the existing
  six-entry shareable-template metric registry. This includes the free-tier
  counters in the inherited real-provider quota corpus. Google RPC's `quota_metric`
  field identifies a named service counter; this is not a wildcard exemption
  for metric-looking paths. The generic Google metric docs do not enumerate
  these historical free-tier names.

Generated output SHA-256s:
- node_internal_modules.txt: `7d3b815774b70967f2cd92c4573369bf0ca6850e39d0b75ce74fc14fb873a6ee`
- jdk_modules.txt: `3fbbfb38311e321c87d2b640b441f31cd424a0a1f8cc90f45ada60c4303d05de`
- public_diagnostic_models.txt: `b4230e3f3e5de12cb5095a5f354340125444aaf4a25af48f006775fa77a4df4a`

Regenerate each registry from the stated public/runtime source, deduplicate and
sort. Integration controls exercise real known metadata and unknown appended
capabilities. No credential or signing files are inputs.
