`english_words.txt` supplies dictionary evidence for owner-local labelled
values, ordinary phrases and independently judged source-identifier segments.
Source identifiers still require XID membership after NFKC, complete atoms and
the 128-byte bound. URI syntax is excluded from that source exception. Explicit
credential contexts and known secret formats retain precedence.

Sources: BSD/macOS `/usr/share/dict/words` and supplemental `/usr/share/dict/web2a`.
The accompanying README attributes the introductory Webster list to James A.
Woods and states that the 1934 copyright has lapsed, according to the supplier.
The supplement contains hyphenated terms and noun/adverbial phrases. A hyphenated
value must occur in this dictionary; joining arbitrary dictionary words with
hyphens does not make a credential ordinary prose.

Source SHA-256s:
- words: `be41ad97963bf8dabedd5871d5d691596175269d540956b0f9965a885c2bbab9`
- web2a: `9313e251fee3e56204db2b284346d61c3a80ce613d7a077c5674f15f9cb33ab3`

Bundled entries: 310,631. Output SHA-256:
`f1f3b910a0bbc8faeafadefaec8890471844afe7d553cd8392665ff980676a87`.
Sorted order is required by the binary-search lookup.

```python
from pathlib import Path
words = set()
for name in ['words', 'web2a']:
    for word in Path('/usr/share/dict', name).read_text().splitlines():
        if word.isascii() and any(ch.isalpha() for ch in word) and all(ch.isalpha() or ch in "-' " for ch in word):
            words.add(word.lower())
Path('english_words.txt').write_text('\n'.join(sorted(words)) + '\n')
```

The detector checks ordinary English inflections and contractions as well.
Negative controls and unknown hyphenated credentials are exercised through
real provider classifiers in `local_redact_round6_tests.rs`.
