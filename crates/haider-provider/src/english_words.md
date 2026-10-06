`english_words.txt` provides dictionary evidence for the owner-local labelled
secret rule. It is separate from `url_words.txt`: a dictionary word never grants
permission to restore an arbitrary URL capability or an entropy-masked token.

Source: the BSD/macOS `/usr/share/dict/words` Webster's Second International list.
Its accompanying `/usr/share/dict/README` says the 1934 copyright has lapsed,
according to the supplier, and credits James A. Woods for the introduction.
Source SHA-256: `be41ad97963bf8dabedd5871d5d691596175269d540956b0f9965a885c2bbab9`.

The bundled file has 234,454 words. The transformation retains ASCII alphabetic
entries, lowercases them, removes duplicates and sorts them. Sorted order is
required by the binary-search lookup. Output SHA-256:
`e264702907de95291865c8435f0b29ca1119fb340ae20aeb9189bda112832aa6`.

```python
from pathlib import Path
words = Path('/usr/share/dict/words').read_text().splitlines()
words = sorted({word.lower() for word in words if word.isascii() and word.isalpha()})
Path('english_words.txt').write_text('\n'.join(words) + '\n')
```

Use the general dictionary instead of adding provider-message words to a growing
exception list. The detector also checks ordinary English inflections. Its
negative controls live in `local_redact_round6_tests.rs`.
