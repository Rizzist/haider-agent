# Advertised tool schemas in 973

Provider requests carry compact call shapes. The daemon registry keeps the full
manifests, typed argument parsing, policy checks and execution bounds. The
Instruct-Pipe admission validator still validates against those full manifests.
No persisted format changes.

The advertisement projection omits string `minLength`/`maxLength` and schema
`default` annotations, including nested properties, array items and conditional
branches. Argument names and enum/const values are preserved. Numeric and array
bounds, required fields, enums, patterns and object structure remain advertised.
`fs_search` advertises `pattern`, `path` and `glob`; legacy `query`, `root` and
`file_glob` remain accepted by runtime parsing and full-manifest validation.

`list_tools` returns rich descriptions and full schemas for currently authorized
registry tools. Process teardown and containment details live there. Promotion
continues to advertise compact schemas and descriptions, and discovery never adds
authority. The initial `spawn_subagent` shape keeps `background` and `wait_ms`; it
waits by default. Rich discovery explains durable handles, bounded observation
and later wait/list/message/cancel operations.
`tool_script` discovery keeps its turn-scoped compact wrapper catalog; its runtime
validator keeps the full contracts. Injected factories retain their declared
documentation unless they explicitly supply a rich discovery catalog.

Chat Completions omits its redundant `strict: false`. Responses keeps the
explicit opt-out because its omitted setting attempts strict normalization;
optional arguments must remain optional. See the
[OpenAI migration guide](https://developers.openai.com/api/docs/guides/migrate-to-responses).

The canonical tool-pack digest and finalized provider prefix identity include
advertised descriptions and schemas. Upgrading therefore causes one prompt-cache
identity change for each affected pack/dialect. Subsequent identical requests
reuse the new identity. Rich discovery documentation is excluded from that digest;
normal discovery promotion and provider/grant changes retain their existing
identity rules. There is no database migration or historical transcript rewrite.

The default Coding pack size is ratcheted by
`instruct_pipe_shrinks_the_advertised_wire_pack`. Its unit is tool name bytes plus
native description bytes plus compact JSON schema bytes; provider JSON framing is
reported separately in real request captures. The full-manifest pin is retained
as a negative control. The lane evidence records a per-tool before/after table,
real loopback-provider request bodies, typed compatibility probes and mutations.
