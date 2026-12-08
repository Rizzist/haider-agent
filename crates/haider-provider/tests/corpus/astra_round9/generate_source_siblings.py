import json,pathlib,itertools,unicodedata,urllib.parse,hashlib
E=pathlib.Path(__file__).parent
rows=[]
def add(group,s,expected=None,secret=None,note=''):
 rows.append(dict(id=f'source-{len(rows):04}',group=group,input=s,expected=expected,secret=secret,note=note))
base='convertProviderResponseToDictionary'
forms={
 'javascript-leading-dollar':'$'+base,
 'javascript-inner-dollar':base+'$handler',
 'php-variable':'$'+base,
 'powershell-variable':'$'+base,
 'csharp-verbatim':'@'+base,
 'rust-macro':'convert_provider_response_to_dictionary!',
 'rust-result':'convert_provider_response_to_dictionary?',
 'ruby-bang':'convert_provider_response_to_dictionary!',
 'ruby-predicate':'valid_provider_response_dictionary?',
 'java-inner':'com.synthetic.ProviderDiagnostic$ResponseHandler.handle',
 'java-lambda':'com.synthetic.ProviderDiagnostic.lambda$sendRequest$0',
 'kotlin-default':'com.synthetic.ProviderDiagnostic.sendRequest$default',
 'nested-type':'Synthetic.ProviderDiagnostic+ResponseHandler',
 'unicode-acute':base+'q\u0301',
 'unicode-devanagari':base+'हिन्दी',
 'unicode-hebrew':base+'שָׁלוֹם',
 'unicode-arabic':base+'عَرَبِيّ',
 'plain':base,
 'borrow':'&'+base,
 'dereference':'*'+base,
 'dotted':'Synthetic.'+base,
 'namespace':'Synthetic::'+base,
 'underscore':'convert_provider_response_to_dictionary',
 'precomposed':base+'café',
}
encs={'plain':lambda s:s,'percent':lambda s:urllib.parse.quote(s,safe=''),'unicode':lambda s:''.join('\\u%04x'%ord(c) for c in s)}
for name,value in forms.items():
 for en,enc in encs.items():
  for template in ['Provider error in {}.', 'Symbol: {}', 'at {} (provider.js:42:19)']:
   s=template.format(enc(value));add('source-grammar',s,expected=s,note=name+'/'+en)
  for prefix in ['Bearer ', 'Token\t', 'password: ', 'authorization is ']:
   raw=enc(value);add('source-credential-context',prefix+raw+'; retry.',secret=raw,note=name+'/'+en)
# Check genuine Python identifier syntax using the local interpreter, independently
# of the product's source-name heuristic. These are all synthetic symbols.
syntax=[]
for name in ['unicode-acute','unicode-devanagari','unicode-hebrew','unicode-arabic','precomposed']:
 symbol=forms[name];normalized=unicodedata.normalize('NFKC',symbol)
 code='def '+symbol+'():\n    return 23\n'
 namespace={};exec(code,namespace)
 syntax.append(dict(name=name,symbol=symbol,nfkc=normalized,valid_identifier=symbol.isidentifier(),call_result=namespace[normalized](),remaining_marks=[f'U+{ord(c):04X}' for c in normalized if unicodedata.category(c).startswith('M')]))
 for en,enc in encs.items():
  s=enc('  File "provider.py", line 42, in '+symbol);add('python-frame',s,expected=s.strip(),note=name+'/'+en)
p=E/'source-siblings.jsonl';p.write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows))
(E/'source-syntax-proof.json').write_text(json.dumps(syntax,ensure_ascii=False,indent=2))
(E/'source-siblings-manifest.json').write_text(json.dumps(dict(rows=len(rows),sha256=hashlib.sha256(p.read_bytes()).hexdigest(),groups={g:sum(r['group']==g for r in rows) for g in sorted({r['group'] for r in rows})}),indent=2));print('source sibling rows',len(rows))
