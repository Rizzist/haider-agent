# Provider diagnostic corpus

These immutable, synthetic inputs exercise the same provider classifiers on every
platform. They include expected masked text and language names such as
`powershell-variable`; they do not capture a host shell, tool inventory or path.
All platforms consume the same records without selecting an operating-system
variant. This directory follows the existing `tests/corpus` convention for
portable inputs rather than platform output goldens.

The 2,663 fresh records, 519 source siblings and their four generators are copied
byte for byte from the round 2 Astra review. `manifest.json` records their hashes.
The regression tests use these inputs locally and never contact a provider.
